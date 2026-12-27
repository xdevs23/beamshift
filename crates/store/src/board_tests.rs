// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt::{self, Write};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use beamshift_core::attachment::StoredAttachment;
use beamshift_core::board::{
    AuthorKind, BoardAuthor, BoardStore, FieldPatch, NewTask, NewTaskRelation, SnippetWriteGuard,
    Task, TaskId, TaskPatch, TaskRelationKind, TaskStatus, TaskStatusGuard, TaskTrack, TaskType,
    TaskWriteGuard,
};
use beamshift_core::board_comment::{
    CommentAttachmentId, CommentBlock, NewTaskComment, TaskCommentRejection,
};
use beamshift_core::board_draft::{DraftKind, NewBoardDraft};
use beamshift_core::board_event::{BoardEventActor, BoardEventKind};
use beamshift_core::board_ledger::{BoardFact, BoardLedgerStore, NewBoardEntry};
use beamshift_core::ledger::ConversationId;
use beamshift_core::mcp_auth::{McpPrincipal, McpRole, McpSubject};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::store::{Database, SchemaVersion};
use beamshift_core::task_snippet::{NewTaskSnippet, TaskSnippetId, TaskSnippetRejection};
use rusqlite::{Connection, params};

use crate::{
    BoardTransitionError, SqliteStore, StoreError, TaskWriteRefusal, apply_migrations,
    configure_connection, migrations::MIGRATIONS,
};

#[derive(Debug)]
enum TrackTestError {
    Io(io::Error),
    Fmt(fmt::Error),
    Store(StoreError),
    Sqlite(rusqlite::Error),
    Comment(TaskCommentRejection),
    Snippet(TaskSnippetRejection),
    MissingTask(TaskId),
    MissingSnippet(TaskSnippetId),
}

impl fmt::Display for TrackTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Fmt(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::Sqlite(err) => err.fmt(formatter),
            Self::Comment(err) => err.fmt(formatter),
            Self::Snippet(err) => err.fmt(formatter),
            Self::MissingTask(id) => write!(formatter, "missing task #{id}"),
            Self::MissingSnippet(id) => write!(formatter, "missing snippet #{id}"),
        }
    }
}

impl Error for TrackTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Fmt(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::Sqlite(err) => Some(err),
            Self::Comment(err) => Some(err),
            Self::Snippet(err) => Some(err),
            Self::MissingTask(_) | Self::MissingSnippet(_) => None,
        }
    }
}

impl From<io::Error> for TrackTestError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<fmt::Error> for TrackTestError {
    fn from(err: fmt::Error) -> Self {
        Self::Fmt(err)
    }
}

impl From<StoreError> for TrackTestError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<TaskSnippetRejection> for TrackTestError {
    fn from(err: TaskSnippetRejection) -> Self {
        Self::Snippet(err)
    }
}

impl From<rusqlite::Error> for TrackTestError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sqlite(err)
    }
}

impl From<TaskCommentRejection> for TrackTestError {
    fn from(err: TaskCommentRejection) -> Self {
        Self::Comment(err)
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, TrackTestError> {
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

fn create_project(store: &SqliteStore, id: &str) -> Result<ProjectId, TrackTestError> {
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
        track: Some(TaskTrack::Manual),
        task_type: None,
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
        track: None,
        task_type: None,
    }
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
    apply_migrations(&mut conn, &pre_v20, &crate::build_permission_registry()?)?;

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
    assert_eq!(status.schema_version, SchemaVersion::new(53));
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
        (20, Some(TaskStatus::Ready), TaskStatus::InProgress, false),
        (21, Some(TaskStatus::Done), TaskStatus::Done, false),
        (31, None, TaskStatus::Ready, false),
    ] {
        let task = find(id).ok_or("missing migrated subtask")?;
        assert_eq!(task.stored_status, expected_stored);
        assert_eq!(task.status, expected_effective);
        assert_eq!(task.paused_by_parent, expected_paused);
    }

    let next_task = store.create_task(
        &new_top_task(&ProjectId::new("proj-m20"), "After upgrade", None),
        None,
    )?;
    assert!(next_task.id.as_i64() > 31);

    let raw_conn = Connection::open(&db_path)?;
    configure_connection(&raw_conn)?;
    let mut fk_stmt = raw_conn.prepare("PRAGMA foreign_key_check;")?;
    let fk_violations: Vec<String> = fk_stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    assert_eq!(fk_violations, [] as [std::string::String; 0]);

    Ok(())
}

#[test]
fn derived_status_pause_resume_and_dashboard_counts() -> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-derived-lifecycle")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-derived")?;

    let parent = store.create_task(&new_top_task(&project_id, "Parent", None), None)?;
    let sub_a = store.create_task(&new_subtask(&project_id, parent.id, "Sub A"), None)?;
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
    let sub_b = store.create_task(&new_subtask(&project_id, parent.id, "Sub B"), None)?;
    assert_eq!(
        set_status(&store, sub_b.id, TaskStatus::InReview)?.status,
        TaskStatus::InReview
    );
    let sub_c = store.create_task(&new_subtask(&project_id, parent.id, "Sub C"), None)?;
    assert_eq!(
        set_status(&store, sub_c.id, TaskStatus::Done)?.status,
        TaskStatus::Done
    );
    let sub_d = store.create_task(&new_subtask(&project_id, parent.id, "Sub D"), None)?;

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

    let parent = store.create_task(
        &new_top_task(&project_id, "Parent", Some(TaskStatus::Recorded)),
        None,
    )?;
    let sub = store.create_task(&new_subtask(&project_id, parent.id, "Sub"), None)?;

    assert!(matches!(
        store.create_task(
            &NewTask {
                status: Some(TaskStatus::InProgress),
                ..new_subtask(&project_id, parent.id, "Bad initial")
            },
            None,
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
    let started_under_ready = set_status(&store, sub.id, TaskStatus::InProgress)?;
    assert_eq!(started_under_ready.status, TaskStatus::InProgress);
    assert_eq!(
        started_under_ready.stored_status,
        Some(TaskStatus::InProgress)
    );
    let computed_parent = store.get_task(parent.id)?.ok_or("missing parent")?;
    assert_eq!(computed_parent.status, TaskStatus::InProgress);
    assert_eq!(computed_parent.stored_status, Some(TaskStatus::Ready));

    let reset_sub = set_status(&store, sub.id, TaskStatus::Ready)?;
    assert_eq!(reset_sub.status, TaskStatus::Ready);
    assert_eq!(reset_sub.stored_status, None);
    let restored_parent = store.get_task(parent.id)?.ok_or("missing parent")?;
    assert_eq!(restored_parent.status, TaskStatus::Ready);
    assert_eq!(restored_parent.stored_status, Some(TaskStatus::Ready));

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

    let parent = store.create_task(
        &new_top_task(&project_id, "Parent", Some(TaskStatus::InProgress)),
        None,
    )?;
    let sub1 = store.create_task(&new_subtask(&project_id, parent.id, "Sub 1"), None)?;
    let sub2 = store.create_task(&new_subtask(&project_id, parent.id, "Sub 2"), None)?;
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
        store.create_task(&new_subtask(&project_id, parent.id, "Late"), None),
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
        store.create_task(&new_subtask(&project_id, parent.id, "After done"), None),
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

    let parent = store.create_task(
        &new_top_task(&project_id, "Active Parent", Some(TaskStatus::InProgress)),
        None,
    )?;
    let untouched = store.create_task(&new_subtask(&project_id, parent.id, "Untouched"), None)?;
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

    let worked = store.create_task(&new_subtask(&project_id, parent.id, "Worked"), None)?;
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

    let recorded_parent = store.create_task(
        &new_top_task(&project_id, "Recorded Parent", Some(TaskStatus::Recorded)),
        None,
    )?;
    let ready_parent = store.create_task(
        &new_top_task(&project_id, "Ready Parent", Some(TaskStatus::Ready)),
        None,
    )?;
    let done_parent = store.create_task(
        &new_top_task(&project_id, "Done Parent", Some(TaskStatus::Done)),
        None,
    )?;
    let active_top = store.create_task(
        &new_top_task(&project_id, "Active Top", Some(TaskStatus::InProgress)),
        None,
    )?;
    let recorded_top = store.create_task(
        &new_top_task(&project_id, "Recorded Top", Some(TaskStatus::Recorded)),
        None,
    )?;

    let nested_active_under_ready =
        set_parent(&store, active_top.id, FieldPatch::Set(ready_parent.id))?;
    assert_eq!(
        nested_active_under_ready.stored_status,
        Some(TaskStatus::InProgress)
    );
    assert_eq!(nested_active_under_ready.status, TaskStatus::InProgress);
    let ready_parent_now = store.get_task(ready_parent.id)?.ok_or("missing parent")?;
    assert_eq!(ready_parent_now.status, TaskStatus::InProgress);
    assert_eq!(ready_parent_now.stored_status, Some(TaskStatus::Ready));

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

    let nested_under_recorded = set_parent(
        &store,
        nested_active_under_ready.id,
        FieldPatch::Set(recorded_parent.id),
    )?;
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
    let relation = store.create_task_relation(
        &NewTaskRelation {
            project_id,
            from_task_id: nested_under_ready.id,
            to_task_id: nested_under_recorded.id,
            kind: TaskRelationKind::RelatedTo,
        },
        None,
    )?;
    assert!(relation.id.as_i64() > 0);

    Ok(())
}

#[test]
fn guarded_draft_rejects_done_subtask_paused_under_recorded_parent() -> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-paused-done-draft")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-paused-draft")?;

    let parent = store.create_task(
        &new_top_task(&project_id, "Parent", Some(TaskStatus::InProgress)),
        None,
    )?;
    let done_sub = store.create_task(&new_subtask(&project_id, parent.id, "Done Sub"), None)?;
    assert_eq!(
        set_status(&store, done_sub.id, TaskStatus::Done)?.status,
        TaskStatus::Done
    );
    let active_sub = store.create_task(&new_subtask(&project_id, parent.id, "Active Sub"), None)?;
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

fn read_backing_track(db_path: &Path, id: TaskId) -> Result<String, TrackTestError> {
    let conn = Connection::open(db_path)?;
    configure_connection(&conn)?;
    let track: String = conn.query_row(
        "SELECT track
         FROM board_fact_task_track
         WHERE task_id = ?1
         ORDER BY entry_row_id DESC, fact_index DESC
         LIMIT 1;",
        params![id.as_i64()],
        |row| row.get(0),
    )?;
    Ok(track)
}

fn append_stale_child_track(
    store: &SqliteStore,
    project_id: &ProjectId,
    id: TaskId,
    track: TaskTrack,
) -> Result<(), TrackTestError> {
    let entry = NewBoardEntry::new(
        project_id.clone(),
        BoardEventActor::user(),
        9_999,
        vec![BoardFact::TaskTrack { task_id: id, track }],
    )
    .map_err(|err| StoreError::from(crate::BoardLedgerStoreError::InvalidStoredEntry(err)))?;
    drop(store.append_entry(&entry, None)?);
    Ok(())
}

#[test]
fn subtask_inherits_parent_track_and_rejects_mismatch_on_create_and_update()
-> Result<(), TrackTestError> {
    let dir = TempDirGuard::new("beamshift-subtask-track-inherit")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-track-inherit")?;

    let orch_parent = store.create_task(
        &NewTask {
            track: Some(TaskTrack::Orchestrated),
            ..new_top_task(&project_id, "Orch Parent", Some(TaskStatus::InProgress))
        },
        None,
    )?;
    let manual_parent = store.create_task(
        &new_top_task(&project_id, "Manual Parent", Some(TaskStatus::InProgress)),
        None,
    )?;

    let orch_sub =
        store.create_task(&new_subtask(&project_id, orch_parent.id, "Orch Sub"), None)?;
    assert_eq!(orch_sub.track, TaskTrack::Orchestrated);
    let reloaded_orch = store
        .get_task(orch_sub.id)?
        .ok_or(TrackTestError::MissingTask(orch_sub.id))?;
    assert_eq!(reloaded_orch.track, TaskTrack::Orchestrated);

    let manual_sub = store.create_task(
        &new_subtask(&project_id, manual_parent.id, "Manual Sub"),
        None,
    )?;
    assert_eq!(manual_sub.track, TaskTrack::Manual);

    let explicit_match = store.create_task(
        &NewTask {
            track: Some(TaskTrack::Orchestrated),
            ..new_subtask(&project_id, orch_parent.id, "Explicit Match")
        },
        None,
    )?;
    assert_eq!(explicit_match.track, TaskTrack::Orchestrated);

    assert!(matches!(
        store.create_task(
            &NewTask {
                track: Some(TaskTrack::Manual),
                ..new_subtask(&project_id, orch_parent.id, "Bad Manual Sub")
            },
            None,
        ),
        Err(StoreError::BoardTransition(
            BoardTransitionError::SubtaskTrackInherited {
                task_id: None,
                parent_task_id,
                parent_track: TaskTrack::Orchestrated,
            }
        )) if parent_task_id == orch_parent.id
    ));
    assert!(matches!(
        store.create_task(
            &NewTask {
                track: Some(TaskTrack::Orchestrated),
                ..new_subtask(&project_id, manual_parent.id, "Bad Orch Sub")
            },
            None,
        ),
        Err(StoreError::BoardTransition(
            BoardTransitionError::SubtaskTrackInherited {
                task_id: None,
                parent_task_id,
                parent_track: TaskTrack::Manual,
            }
        )) if parent_task_id == manual_parent.id
    ));

    assert!(matches!(
        store.update_task(
            orch_sub.id,
            &TaskPatch {
                track: Some(TaskTrack::Manual),
                ..TaskPatch::default()
            },
            None,
        ),
        Err(StoreError::BoardTransition(
            BoardTransitionError::SubtaskTrackInherited {
                task_id: Some(task_id),
                parent_task_id,
                parent_track: TaskTrack::Orchestrated,
            }
        )) if task_id == orch_sub.id && parent_task_id == orch_parent.id
    ));

    let same_track = store.update_task(
        orch_sub.id,
        &TaskPatch {
            track: Some(TaskTrack::Orchestrated),
            ..TaskPatch::default()
        },
        None,
    )?;
    assert_eq!(same_track.track, TaskTrack::Orchestrated);

    Ok(())
}

#[test]
fn parent_track_change_syncs_subtasks_and_legacy_mismatch_derives_on_read()
-> Result<(), TrackTestError> {
    let dir = TempDirGuard::new("beamshift-subtask-track-sync")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-track-sync")?;
    let db_path = dir.path.join("state.db");

    let parent = store.create_task(
        &new_top_task(&project_id, "Parent", Some(TaskStatus::InProgress)),
        None,
    )?;
    let sub1 = store.create_task(&new_subtask(&project_id, parent.id, "Sub 1"), None)?;
    let sub2 = store.create_task(&new_subtask(&project_id, parent.id, "Sub 2"), None)?;

    let updated_parent = store.update_task(
        parent.id,
        &TaskPatch {
            track: Some(TaskTrack::Orchestrated),
            ..TaskPatch::default()
        },
        None,
    )?;
    assert_eq!(updated_parent.track, TaskTrack::Orchestrated);

    let board = store.load_board(&project_id)?;
    for sub_id in [sub1.id, sub2.id] {
        let fetched = store
            .get_task(sub_id)?
            .ok_or(TrackTestError::MissingTask(sub_id))?;
        assert_eq!(fetched.track, TaskTrack::Orchestrated);
        let in_board = board
            .tasks
            .iter()
            .find(|task| task.id == sub_id)
            .ok_or(TrackTestError::MissingTask(sub_id))?;
        assert_eq!(in_board.track, TaskTrack::Orchestrated);
        assert_eq!(read_backing_track(&db_path, sub_id)?, "orchestrated");
    }

    append_stale_child_track(&store, &project_id, sub1.id, TaskTrack::Manual)?;
    let derived_from_orch_parent = store
        .get_task(sub1.id)?
        .ok_or(TrackTestError::MissingTask(sub1.id))?;
    assert_eq!(derived_from_orch_parent.track, TaskTrack::Orchestrated);
    let board_after_stale = store.load_board(&project_id)?;
    let stale_in_board = board_after_stale
        .tasks
        .iter()
        .find(|task| task.id == sub1.id)
        .ok_or(TrackTestError::MissingTask(sub1.id))?;
    assert_eq!(stale_in_board.track, TaskTrack::Orchestrated);

    let reverted_parent = store.update_task(
        parent.id,
        &TaskPatch {
            track: Some(TaskTrack::Manual),
            ..TaskPatch::default()
        },
        None,
    )?;
    assert_eq!(reverted_parent.track, TaskTrack::Manual);
    assert_eq!(read_backing_track(&db_path, sub2.id)?, "manual");

    Ok(())
}

#[test]
fn nest_inherits_parent_track_and_promote_preserves_inherited_track() -> Result<(), TrackTestError>
{
    let dir = TempDirGuard::new("beamshift-subtask-track-reparent")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-track-reparent")?;
    let db_path = dir.path.join("state.db");

    let orch_parent = store.create_task(
        &NewTask {
            track: Some(TaskTrack::Orchestrated),
            ..new_top_task(&project_id, "Orch Parent", Some(TaskStatus::InProgress))
        },
        None,
    )?;
    let manual_top = store.create_task(
        &new_top_task(&project_id, "Manual Top", Some(TaskStatus::Recorded)),
        None,
    )?;

    assert!(matches!(
        store.update_task(
            manual_top.id,
            &TaskPatch {
                parent_task_id: FieldPatch::Set(orch_parent.id),
                track: Some(TaskTrack::Manual),
                ..TaskPatch::default()
            },
            None,
        ),
        Err(StoreError::BoardTransition(
            BoardTransitionError::SubtaskTrackInherited {
                task_id: Some(task_id),
                parent_task_id,
                parent_track: TaskTrack::Orchestrated,
            }
        )) if task_id == manual_top.id && parent_task_id == orch_parent.id
    ));

    let nested = set_parent(&store, manual_top.id, FieldPatch::Set(orch_parent.id))?;
    assert_eq!(nested.track, TaskTrack::Orchestrated);
    assert_eq!(read_backing_track(&db_path, manual_top.id)?, "orchestrated");

    append_stale_child_track(&store, &project_id, manual_top.id, TaskTrack::Manual)?;
    let promoted = set_parent(&store, manual_top.id, FieldPatch::Clear)?;
    assert_eq!(promoted.parent_task_id, None);
    assert_eq!(promoted.track, TaskTrack::Orchestrated);
    let reloaded = store
        .get_task(manual_top.id)?
        .ok_or(TrackTestError::MissingTask(manual_top.id))?;
    assert_eq!(reloaded.track, TaskTrack::Orchestrated);
    assert_eq!(read_backing_track(&db_path, manual_top.id)?, "orchestrated");

    Ok(())
}

#[test]
fn guarded_create_and_reparent_enforce_parent_track_authorization() -> Result<(), TrackTestError> {
    let dir = TempDirGuard::new("beamshift-subtask-track-guard")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-track-guard")?;

    let orch_parent = store.create_task(
        &NewTask {
            track: Some(TaskTrack::Orchestrated),
            ..new_top_task(&project_id, "Orch Parent", Some(TaskStatus::InProgress))
        },
        None,
    )?;
    let manual_top = store.create_task(
        &new_top_task(&project_id, "Manual Top", Some(TaskStatus::Recorded)),
        None,
    )?;

    let manual_only_guard = TaskWriteGuard {
        project_id: project_id.clone(),
        actor: BoardEventActor::user(),
        allowed_tracks: BTreeSet::from([TaskTrack::Manual]),
        allow_track_change: true,
        status_guard: TaskStatusGuard::Unrestricted,
    };

    assert!(matches!(
        store.create_task(
            &new_subtask(&project_id, orch_parent.id, "Bypass Sub"),
            Some(&manual_only_guard),
        ),
        Err(StoreError::TaskWriteRefused(
            TaskWriteRefusal::CreateTrackNotAllowed {
                track: TaskTrack::Orchestrated,
            }
        ))
    ));
    assert!(matches!(
        store.update_task(
            manual_top.id,
            &TaskPatch {
                parent_task_id: FieldPatch::Set(orch_parent.id),
                ..TaskPatch::default()
            },
            Some(&manual_only_guard),
        ),
        Err(StoreError::TaskWriteRefused(
            TaskWriteRefusal::TrackNotAllowed {
                id,
                track: TaskTrack::Orchestrated,
            }
        )) if id == orch_parent.id.as_i64()
    ));

    Ok(())
}

#[test]
fn reparent_across_tracks_refused_without_allow_track_change() -> Result<(), TrackTestError> {
    let dir = TempDirGuard::new("beamshift-subtask-track-change-guard")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-track-change-guard")?;

    let orch_parent = store.create_task(
        &NewTask {
            track: Some(TaskTrack::Orchestrated),
            ..new_top_task(&project_id, "Orch Parent", Some(TaskStatus::InProgress))
        },
        None,
    )?;
    let manual_parent = store.create_task(
        &new_top_task(&project_id, "Manual Parent", Some(TaskStatus::InProgress)),
        None,
    )?;
    let manual_top = store.create_task(
        &new_top_task(&project_id, "Manual Top", Some(TaskStatus::Recorded)),
        None,
    )?;

    let no_track_change_guard = TaskWriteGuard {
        project_id: project_id.clone(),
        actor: BoardEventActor::user(),
        allowed_tracks: BTreeSet::from([TaskTrack::Manual, TaskTrack::Orchestrated]),
        allow_track_change: false,
        status_guard: TaskStatusGuard::Unrestricted,
    };

    assert!(matches!(
        store.create_task(
            &NewTask {
                track: Some(TaskTrack::Orchestrated),
                ..new_top_task(&project_id, "Top Orch", Some(TaskStatus::Recorded))
            },
            Some(&no_track_change_guard),
        ),
        Err(StoreError::TaskWriteRefused(
            TaskWriteRefusal::CreateTrackNotAllowed {
                track: TaskTrack::Orchestrated,
            }
        ))
    ));
    assert!(matches!(
        store.update_task(
            manual_top.id,
            &TaskPatch {
                track: Some(TaskTrack::Orchestrated),
                ..TaskPatch::default()
            },
            Some(&no_track_change_guard),
        ),
        Err(StoreError::TaskWriteRefused(
            TaskWriteRefusal::TrackChangeNotAllowed {
                id,
                from: TaskTrack::Manual,
                to: TaskTrack::Orchestrated,
            }
        )) if id == manual_top.id.as_i64()
    ));
    assert!(matches!(
        store.update_task(
            manual_top.id,
            &TaskPatch {
                parent_task_id: FieldPatch::Set(orch_parent.id),
                ..TaskPatch::default()
            },
            Some(&no_track_change_guard),
        ),
        Err(StoreError::TaskWriteRefused(
            TaskWriteRefusal::TrackChangeNotAllowed {
                id,
                from: TaskTrack::Manual,
                to: TaskTrack::Orchestrated,
            }
        )) if id == manual_top.id.as_i64()
    ));

    let same_track_nested = store.update_task(
        manual_top.id,
        &TaskPatch {
            parent_task_id: FieldPatch::Set(manual_parent.id),
            ..TaskPatch::default()
        },
        Some(&no_track_change_guard),
    )?;
    assert_eq!(same_track_nested.parent_task_id, Some(manual_parent.id));
    assert_eq!(same_track_nested.track, TaskTrack::Manual);

    Ok(())
}

fn manual_only_relation_guard(project_id: &ProjectId, actor: BoardEventActor) -> TaskWriteGuard {
    TaskWriteGuard {
        project_id: project_id.clone(),
        actor,
        allowed_tracks: BTreeSet::from([TaskTrack::Manual]),
        allow_track_change: false,
        status_guard: TaskStatusGuard::Unrestricted,
    }
}

#[test]
fn guarded_task_relations_record_actor_and_block_cross_project_delete() -> Result<(), TrackTestError>
{
    let dir = TempDirGuard::new("beamshift-guarded-rel-actor")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_a = create_project(&store, "proj-rel-a")?;
    let project_b = create_project(&store, "proj-rel-b")?;

    let manual_a1 = store.create_task(
        &new_top_task(&project_a, "Manual A1", Some(TaskStatus::InProgress)),
        None,
    )?;
    let manual_a2 = store.create_task(
        &new_top_task(&project_a, "Manual A2", Some(TaskStatus::Ready)),
        None,
    )?;
    let other_b1 = store.create_task(
        &new_top_task(&project_b, "Other B1", Some(TaskStatus::Ready)),
        None,
    )?;
    let other_b2 = store.create_task(
        &new_top_task(&project_b, "Other B2", Some(TaskStatus::Ready)),
        None,
    )?;
    let other_rel = store.create_task_relation(
        &NewTaskRelation {
            project_id: project_b.clone(),
            from_task_id: other_b1.id,
            to_task_id: other_b2.id,
            kind: TaskRelationKind::DependsOn,
        },
        None,
    )?;

    let agent_actor = BoardEventActor {
        kind: AuthorKind::Agent,
        label: String::from("Manager Agent"),
        subject: Some(String::from("manager:7")),
        link_id: None,
    };
    let manual_guard = manual_only_relation_guard(&project_a, agent_actor.clone());

    assert_eq!(
        store.delete_task_relation(other_rel.id, Some(&manual_guard))?,
        None
    );
    assert!(
        store
            .load_board(&project_b)?
            .task_relations
            .iter()
            .any(|rel| rel.id == other_rel.id)
    );

    let cursor_before = store.latest_board_event_cursor(&project_a)?;
    let created = store.create_task_relation(
        &NewTaskRelation {
            project_id: project_a.clone(),
            from_task_id: manual_a1.id,
            to_task_id: manual_a2.id,
            kind: TaskRelationKind::DependsOn,
        },
        Some(&manual_guard),
    )?;
    assert_eq!(
        store.delete_task_relation(created.id, Some(&manual_guard))?,
        Some(created)
    );

    let events = store.list_board_events_since(&project_a, cursor_before, 10)?;
    assert_eq!(events.len(), 2);
    for event in &events {
        assert_eq!(event.kind, BoardEventKind::RelationChanged);
        assert_eq!(event.actor_kind, agent_actor.kind);
        assert_eq!(event.actor_label, agent_actor.label);
        assert_eq!(event.actor_subject, agent_actor.subject);
    }
    assert!(events[0].summary.starts_with("Added relation:"));
    assert!(events[1].summary.starts_with("Removed relation:"));

    Ok(())
}

#[test]
fn guarded_task_relations_refuse_disallowed_track_endpoints_including_subtasks()
-> Result<(), TrackTestError> {
    let dir = TempDirGuard::new("beamshift-guarded-rel-track")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_a = create_project(&store, "proj-rel-track")?;

    let manual_task = store.create_task(
        &new_top_task(&project_a, "Manual Task", Some(TaskStatus::InProgress)),
        None,
    )?;
    let orch_parent = store.create_task(
        &NewTask {
            track: Some(TaskTrack::Orchestrated),
            ..new_top_task(&project_a, "Orch Parent", Some(TaskStatus::InProgress))
        },
        None,
    )?;
    let orch_sub = store.create_task(&new_subtask(&project_a, orch_parent.id, "Orch Sub"), None)?;
    assert_eq!(orch_sub.track, TaskTrack::Orchestrated);

    let manual_guard = manual_only_relation_guard(&project_a, BoardEventActor::user());

    for (from_task_id, to_task_id, kind) in [
        (manual_task.id, orch_sub.id, TaskRelationKind::DependsOn),
        (orch_sub.id, manual_task.id, TaskRelationKind::RelatedTo),
    ] {
        assert!(matches!(
            store.create_task_relation(
                &NewTaskRelation {
                    project_id: project_a.clone(),
                    from_task_id,
                    to_task_id,
                    kind,
                },
                Some(&manual_guard),
            ),
            Err(StoreError::TaskWriteRefused(
                TaskWriteRefusal::TrackNotAllowed {
                    id,
                    track: TaskTrack::Orchestrated,
                }
            )) if id == orch_sub.id.as_i64()
        ));
    }

    let cross_track_rel = store.create_task_relation(
        &NewTaskRelation {
            project_id: project_a.clone(),
            from_task_id: manual_task.id,
            to_task_id: orch_sub.id,
            kind: TaskRelationKind::RelatedTo,
        },
        None,
    )?;
    assert!(matches!(
        store.delete_task_relation(cross_track_rel.id, Some(&manual_guard)),
        Err(StoreError::TaskWriteRefused(
            TaskWriteRefusal::TrackNotAllowed {
                id,
                track: TaskTrack::Orchestrated,
            }
        )) if id == orch_sub.id.as_i64()
    ));
    assert!(
        store
            .load_board(&project_a)?
            .task_relations
            .iter()
            .any(|rel| rel.id == cross_track_rel.id)
    );

    Ok(())
}

fn seed_v22_comments_db(db_path: &Path) -> Result<(), TrackTestError> {
    let mut conn = Connection::open(db_path)?;
    configure_connection(&conn)?;
    let pre_v23: Vec<_> = MIGRATIONS
        .iter()
        .filter(|migration| migration.version < SchemaVersion::new(23))
        .copied()
        .collect();
    apply_migrations(&mut conn, &pre_v23, &crate::build_permission_registry()?)?;

    let statements = [
        "INSERT INTO projects (id, name, root_path, created_at, updated_at)
         VALUES ('proj-v22', 'Legacy Comments', '/tmp/v22-comments', 1, 1);",
        "INSERT INTO tasks (id, project_id, title, description, status, track, created_at, updated_at)
         VALUES (10, 'proj-v22', 'Task', '', 'ready', 'manual', 1, 1);",
        "INSERT INTO task_comments (id, task_id, parent_comment_id, author_kind, author_label, body, created_at, updated_at)
         VALUES (100, 10, NULL, 'user', 'User', 'First legacy comment', 10, 10);",
        "INSERT INTO task_comments (id, task_id, parent_comment_id, author_kind, author_label, body, created_at, updated_at)
         VALUES (101, 10, 100, 'agent', 'PM', 'Legacy reply body', 20, 20);",
    ];
    for sql in statements {
        assert_eq!(conn.execute(sql, [])?, 1);
    }
    Ok(())
}

struct TestAttachmentSpec<'a> {
    id: &'a str,
    name: &'a str,
    media_type: &'a str,
    size_bytes: u64,
}

fn create_attachment_comment(
    store: &SqliteStore,
    task_id: TaskId,
    parent_comment_id: Option<beamshift_core::board_comment::TaskCommentId>,
    body: Option<&str>,
    spec: &TestAttachmentSpec<'_>,
) -> Result<beamshift_core::board_comment::TaskComment, TrackTestError> {
    let comment = store.create_task_comment(
        task_id,
        &NewTaskComment::from_parts(
            parent_comment_id,
            BoardAuthor::user(),
            body.map(str::to_owned),
            vec![(
                CommentAttachmentId::new(spec.id),
                StoredAttachment {
                    storage_name: spec.name.to_owned(),
                    display_name: spec.name.to_owned(),
                    media_type: spec.media_type.to_owned(),
                    size_bytes: spec.size_bytes,
                },
            )],
        )?,
        None,
    )?;
    Ok(comment)
}

#[test]
fn migration_23_migrates_comment_bodies_and_enforces_attachment_constraints()
-> Result<(), TrackTestError> {
    let dir = TempDirGuard::new("beamshift-m23-upgrade")?;
    let db_path = dir.path.join("state.db");
    seed_v22_comments_db(&db_path)?;

    let store = SqliteStore::open(&dir.path)?;
    let status = store.status()?;
    assert_eq!(status.schema_version, SchemaVersion::new(53));
    assert!(status.foreign_keys_enabled);

    let project_id = ProjectId::new("proj-v22");
    let board = store.load_board(&project_id)?;
    assert_eq!(board.comments.len(), 2);
    assert_eq!(board.comments[0].id.as_i64(), 100);
    assert_eq!(
        board.comments[0].blocks,
        vec![CommentBlock::Text {
            content: String::from("First legacy comment"),
        }]
    );
    assert_eq!(board.comments[1].id.as_i64(), 101);
    assert_eq!(
        board.comments[1]
            .parent_comment_id
            .map(beamshift_core::board_comment::TaskCommentId::as_i64),
        Some(100)
    );
    assert_eq!(
        board.comments[1].blocks,
        vec![CommentBlock::Text {
            content: String::from("Legacy reply body"),
        }]
    );

    let attachment_only = create_attachment_comment(
        &store,
        TaskId::new(10),
        None,
        None,
        &TestAttachmentSpec {
            id: "att-uuid-1",
            name: "shot.png",
            media_type: "image/png",
            size_bytes: 2048,
        },
    )?;
    assert!(attachment_only.id.as_i64() > 101);
    assert_eq!(attachment_only.blocks.len(), 1);
    assert!(attachment_only.text_content().is_none());

    assert!(
        store
            .find_comment_attachment(&project_id, &CommentAttachmentId::new("att-uuid-1"))?
            .is_some()
    );
    assert!(
        store
            .find_comment_attachment(
                &ProjectId::new("other-project"),
                &CommentAttachmentId::new("att-uuid-1"),
            )?
            .is_none()
    );

    Ok(())
}

#[test]
fn deleting_comments_subtrees_and_tasks_hides_attachments_in_fold() -> Result<(), TrackTestError> {
    let dir = TempDirGuard::new("beamshift-comment-cascade")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-cascade")?;

    let parent = store.create_task(
        &new_top_task(&project_id, "Parent", Some(TaskStatus::InProgress)),
        None,
    )?;
    let child = store.create_task(&new_subtask(&project_id, parent.id, "Child"), None)?;

    let root_comment = create_attachment_comment(
        &store,
        parent.id,
        None,
        Some("Root"),
        &TestAttachmentSpec {
            id: "att-root",
            name: "root.png",
            media_type: "image/png",
            size_bytes: 100,
        },
    )?;
    let reply_comment = create_attachment_comment(
        &store,
        parent.id,
        Some(root_comment.id),
        None,
        &TestAttachmentSpec {
            id: "att-reply",
            name: "reply.pdf",
            media_type: "application/pdf",
            size_bytes: 200,
        },
    )?;
    assert_eq!(reply_comment.parent_comment_id, Some(root_comment.id));

    assert!(store.delete_task_comment(root_comment.id)?);
    assert!(
        store
            .find_comment_attachment(&project_id, &CommentAttachmentId::new("att-root"))?
            .is_none()
    );
    assert!(
        store
            .find_comment_attachment(&project_id, &CommentAttachmentId::new("att-reply"))?
            .is_none()
    );

    let parent_c = create_attachment_comment(
        &store,
        parent.id,
        None,
        None,
        &TestAttachmentSpec {
            id: "att-parent-task",
            name: "parent-task.png",
            media_type: "image/png",
            size_bytes: 300,
        },
    )?;
    assert!(parent_c.id.as_i64() > 0);
    let child_c = create_attachment_comment(
        &store,
        child.id,
        None,
        None,
        &TestAttachmentSpec {
            id: "att-child-task",
            name: "child-task.txt",
            media_type: "text/plain",
            size_bytes: 400,
        },
    )?;
    assert!(child_c.id.as_i64() > 0);

    assert!(store.delete_task(parent.id)?);
    assert!(
        store
            .find_comment_attachment(&project_id, &CommentAttachmentId::new("att-child-task"))?
            .is_none()
    );

    Ok(())
}

struct GuardedSnippetFixture {
    store: SqliteStore,
    project_a: ProjectId,
    project_b: ProjectId,
    manual_parent: Task,
    manual_child: Task,
    manual_sibling: Task,
    manual_other: Task,
    orch_task: Task,
    other_project_task: Task,
}

fn setup_guarded_snippet_fixture(
    data_dir: &Path,
    primary_project_id: &str,
    other_project_id: &str,
) -> Result<GuardedSnippetFixture, TrackTestError> {
    let store = SqliteStore::open(data_dir)?;
    let project_a = create_project(&store, primary_project_id)?;
    let project_b = create_project(&store, other_project_id)?;

    let manual_parent = store.create_task(
        &new_top_task(&project_a, "Manual Parent", Some(TaskStatus::InProgress)),
        None,
    )?;
    let manual_child = store.create_task(
        &new_subtask(&project_a, manual_parent.id, "Manual Child"),
        None,
    )?;
    let manual_sibling = store.create_task(
        &new_subtask(&project_a, manual_parent.id, "Manual Sibling"),
        None,
    )?;
    let manual_other = store.create_task(
        &new_top_task(&project_a, "Manual Other", Some(TaskStatus::Ready)),
        None,
    )?;
    let orch_task = store.create_task(
        &NewTask {
            track: Some(TaskTrack::Orchestrated),
            ..new_top_task(&project_a, "Orch Task", Some(TaskStatus::Ready))
        },
        None,
    )?;
    let other_project_task = store.create_task(
        &new_top_task(&project_b, "Project B Task", Some(TaskStatus::Ready)),
        None,
    )?;

    Ok(GuardedSnippetFixture {
        store,
        project_a,
        project_b,
        manual_parent,
        manual_child,
        manual_sibling,
        manual_other,
        orch_task,
        other_project_task,
    })
}

fn pm_snippet_actor() -> BoardEventActor {
    BoardEventActor {
        kind: AuthorKind::Agent,
        label: String::from("Project Manager"),
        subject: Some(String::from("manager:42")),
        link_id: None,
    }
}

fn snippet_guard(write: &TaskWriteGuard, scoped_task_id: Option<TaskId>) -> SnippetWriteGuard {
    SnippetWriteGuard {
        write: write.clone(),
        scoped_task_id,
    }
}

#[test]
fn guarded_task_snippet_create_enforces_project_track_and_scope() -> Result<(), TrackTestError> {
    let dir = TempDirGuard::new("beamshift-guarded-snippets-create")?;
    let fx = setup_guarded_snippet_fixture(&dir.path, "proj-snip-ca", "proj-snip-cb")?;
    let manual_only_write = manual_only_relation_guard(&fx.project_a, pm_snippet_actor());
    let manual_only_guard = snippet_guard(&manual_only_write, None);
    let parent_scoped_guard = snippet_guard(&manual_only_write, Some(fx.manual_parent.id));
    let child_scoped_guard = snippet_guard(&manual_only_write, Some(fx.manual_child.id));
    let disallowed_track_scoped_guard = snippet_guard(&manual_only_write, Some(fx.orch_task.id));
    let missing_scoped_guard = snippet_guard(&manual_only_write, Some(TaskId::new(999_999)));
    let quote = NewTaskSnippet::new(String::from("Keep the exact wording."), "User chat")?;

    assert!(matches!(
        fx.store
            .create_task_snippet(fx.other_project_task.id, &quote, Some(&manual_only_guard)),
        Err(StoreError::TaskNotFound { id }) if id == fx.other_project_task.id.as_i64()
    ));
    assert!(matches!(
        fx.store
            .create_task_snippet(fx.orch_task.id, &quote, Some(&manual_only_guard)),
        Err(StoreError::TaskWriteRefused(
            TaskWriteRefusal::TrackNotAllowed {
                id,
                track: TaskTrack::Orchestrated,
            }
        )) if id == fx.orch_task.id.as_i64()
    ));
    for out_of_scope_id in [fx.manual_other.id, fx.orch_task.id] {
        assert!(matches!(
            fx.store
                .create_task_snippet(out_of_scope_id, &quote, Some(&parent_scoped_guard)),
            Err(StoreError::TaskNotFound { id }) if id == out_of_scope_id.as_i64()
        ));
    }
    for out_of_scope_id in [fx.manual_sibling.id, fx.manual_other.id] {
        assert!(matches!(
            fx.store
                .create_task_snippet(out_of_scope_id, &quote, Some(&child_scoped_guard)),
            Err(StoreError::TaskNotFound { id }) if id == out_of_scope_id.as_i64()
        ));
    }
    assert!(matches!(
        fx.store.create_task_snippet(
            fx.orch_task.id,
            &quote,
            Some(&disallowed_track_scoped_guard)
        ),
        Err(StoreError::TaskNotFound { id }) if id == fx.orch_task.id.as_i64()
    ));
    assert!(matches!(
        fx.store
            .create_task_snippet(fx.manual_parent.id, &quote, Some(&missing_scoped_guard)),
        Err(StoreError::TaskNotFound { id }) if id == fx.manual_parent.id.as_i64()
    ));

    let parent_snippet =
        fx.store
            .create_task_snippet(fx.manual_parent.id, &quote, Some(&parent_scoped_guard))?;
    let child_snippet =
        fx.store
            .create_task_snippet(fx.manual_child.id, &quote, Some(&parent_scoped_guard))?;
    let child_self_snippet =
        fx.store
            .create_task_snippet(fx.manual_child.id, &quote, Some(&child_scoped_guard))?;
    let child_parent_snippet =
        fx.store
            .create_task_snippet(fx.manual_parent.id, &quote, Some(&child_scoped_guard))?;
    assert_eq!(parent_snippet.task_id, fx.manual_parent.id);
    assert_eq!(child_snippet.task_id, fx.manual_child.id);
    assert_eq!(child_self_snippet.task_id, fx.manual_child.id);
    assert_eq!(child_parent_snippet.task_id, fx.manual_parent.id);
    Ok(())
}

#[test]
fn guarded_task_snippet_delete_enforces_isolation_and_records_actor() -> Result<(), TrackTestError>
{
    let dir = TempDirGuard::new("beamshift-guarded-snippets-delete")?;
    let fx = setup_guarded_snippet_fixture(&dir.path, "proj-snip-da", "proj-snip-db")?;
    let quote = NewTaskSnippet::new(String::from("Keep the exact wording."), "User chat")?;
    let other_project_snippet =
        fx.store
            .create_task_snippet(fx.other_project_task.id, &quote, None)?;
    let other_snippet = fx
        .store
        .create_task_snippet(fx.manual_other.id, &quote, None)?;
    let orch_snippet = fx
        .store
        .create_task_snippet(fx.orch_task.id, &quote, None)?;

    let manual_only_write = manual_only_relation_guard(&fx.project_a, pm_snippet_actor());
    let manual_only_guard = snippet_guard(&manual_only_write, None);
    let parent_scoped_guard = snippet_guard(&manual_only_write, Some(fx.manual_parent.id));

    let created_on_parent =
        fx.store
            .create_task_snippet(fx.manual_parent.id, &quote, Some(&parent_scoped_guard))?;
    let created_on_child =
        fx.store
            .create_task_snippet(fx.manual_child.id, &quote, Some(&parent_scoped_guard))?;

    assert!(
        fx.store
            .delete_task_snippet(other_project_snippet.id, Some(&manual_only_guard))?
            .is_none()
    );
    assert_eq!(fx.store.load_board(&fx.project_b)?.task_snippets.len(), 1);
    assert!(
        fx.store
            .delete_task_snippet(TaskSnippetId::new(999_999), Some(&manual_only_guard))?
            .is_none()
    );
    assert!(matches!(
        fx.store
            .delete_task_snippet(orch_snippet.id, Some(&manual_only_guard)),
        Err(StoreError::TaskWriteRefused(
            TaskWriteRefusal::TrackNotAllowed {
                id,
                track: TaskTrack::Orchestrated,
            }
        )) if id == fx.orch_task.id.as_i64()
    ));
    assert!(
        fx.store
            .delete_task_snippet(other_snippet.id, Some(&parent_scoped_guard))?
            .is_none()
    );
    assert!(
        fx.store
            .delete_task_snippet(orch_snippet.id, Some(&parent_scoped_guard))?
            .is_none()
    );

    let deleted_parent = fx
        .store
        .delete_task_snippet(created_on_parent.id, Some(&parent_scoped_guard))?
        .ok_or(TrackTestError::MissingSnippet(created_on_parent.id))?;
    assert_eq!(deleted_parent, created_on_parent);
    let deleted_child = fx
        .store
        .delete_task_snippet(created_on_child.id, Some(&parent_scoped_guard))?
        .ok_or(TrackTestError::MissingSnippet(created_on_child.id))?;
    assert_eq!(deleted_child, created_on_child);

    let agent_events: Vec<_> = fx
        .store
        .list_board_events_since(&fx.project_a, 0, 100)?
        .into_iter()
        .filter(|event| {
            event.kind == BoardEventKind::SnippetChanged
                && event.actor_subject.as_deref() == Some("manager:42")
        })
        .collect();
    assert_eq!(agent_events.len(), 4);
    assert!(agent_events.iter().all(
        |event| event.actor_kind == AuthorKind::Agent && event.actor_label == "Project Manager"
    ));
    assert_eq!(
        fx.store
            .load_board(&fx.project_a)?
            .task_snippets
            .iter()
            .map(|snippet| snippet.id)
            .collect::<Vec<_>>(),
        vec![other_snippet.id, orch_snippet.id]
    );
    Ok(())
}

#[test]
fn guarded_task_snippet_delete_allows_subtask_scope_and_parent_only() -> Result<(), TrackTestError>
{
    let dir = TempDirGuard::new("beamshift-guarded-snippets-subtask-delete")?;
    let fx = setup_guarded_snippet_fixture(&dir.path, "proj-snip-sa", "proj-snip-sb")?;
    let quote = NewTaskSnippet::new(String::from("Keep the exact wording."), "User chat")?;
    let other_snippet = fx
        .store
        .create_task_snippet(fx.manual_other.id, &quote, None)?;
    let sibling_snippet = fx
        .store
        .create_task_snippet(fx.manual_sibling.id, &quote, None)?;

    let manual_only_write = manual_only_relation_guard(&fx.project_a, pm_snippet_actor());
    let child_scoped_guard = snippet_guard(&manual_only_write, Some(fx.manual_child.id));

    let parent_snippet =
        fx.store
            .create_task_snippet(fx.manual_parent.id, &quote, Some(&child_scoped_guard))?;
    let child_snippet =
        fx.store
            .create_task_snippet(fx.manual_child.id, &quote, Some(&child_scoped_guard))?;

    assert!(
        fx.store
            .delete_task_snippet(sibling_snippet.id, Some(&child_scoped_guard))?
            .is_none()
    );
    assert!(
        fx.store
            .delete_task_snippet(other_snippet.id, Some(&child_scoped_guard))?
            .is_none()
    );

    let deleted_parent = fx
        .store
        .delete_task_snippet(parent_snippet.id, Some(&child_scoped_guard))?
        .ok_or(TrackTestError::MissingSnippet(parent_snippet.id))?;
    assert_eq!(deleted_parent, parent_snippet);
    let deleted_child = fx
        .store
        .delete_task_snippet(child_snippet.id, Some(&child_scoped_guard))?
        .ok_or(TrackTestError::MissingSnippet(child_snippet.id))?;
    assert_eq!(deleted_child, child_snippet);

    assert_eq!(
        fx.store
            .load_board(&fx.project_a)?
            .task_snippets
            .iter()
            .map(|snippet| snippet.id)
            .collect::<Vec<_>>(),
        vec![sibling_snippet.id, other_snippet.id]
    );
    Ok(())
}

#[test]
fn migration_31_defaults_existing_tasks_to_todo_and_enforces_check() -> Result<(), TrackTestError> {
    let dir = TempDirGuard::new("beamshift-m31-task-type")?;
    let db_path = dir.path.join("state.db");

    {
        let mut conn = Connection::open(&db_path)?;
        configure_connection(&conn)?;
        let pre_v31: Vec<_> = MIGRATIONS
            .iter()
            .filter(|migration| migration.version < SchemaVersion::new(31))
            .copied()
            .collect();
        apply_migrations(&mut conn, &pre_v31, &crate::build_permission_registry()?)?;
        let inserted_project = conn.execute(
            "INSERT INTO projects (id, name, root_path, created_at, updated_at)
             VALUES ('proj-m31', 'M31', '/tmp/m31', 1, 1);",
            [],
        )?;
        assert_eq!(inserted_project, 1);
        let inserted_task = conn.execute(
            "INSERT INTO tasks (id, project_id, parent_task_id, title, description, status, track, created_at, updated_at)
             VALUES (41, 'proj-m31', NULL, 'Pre-existing task', '', 'ready', 'manual', 1, 1);",
            [],
        )?;
        assert_eq!(inserted_task, 1);
    }

    let store = SqliteStore::open(&dir.path)?;
    let status = store.status()?;
    assert_eq!(status.schema_version, SchemaVersion::new(53));
    assert!(status.foreign_keys_enabled);

    let loaded = store
        .get_task(TaskId::new(41))?
        .ok_or(TrackTestError::MissingTask(TaskId::new(41)))?;
    assert_eq!(loaded.task_type, TaskType::Todo);

    let invalid_insert = store.transact(|tx| {
        let entry_row_id: i64 = tx
            .query_row(
                "SELECT MIN(row_id) FROM board_entries WHERE project_id = 'proj-m31';",
                [],
                |row| row.get(0),
            )
            .map_err(|source| StoreError::Query {
                operation: "find_entry_row_id_for_task_type_check",
                source,
            })?;
        let inserted_fact = tx
            .execute(
                "INSERT INTO board_entry_facts
                    (entry_row_id, fact_index, fact_kind, entity_kind, entity_id)
                 VALUES (?1, 99, 'task_type', 'task', 41);",
                params![entry_row_id],
            )
            .map_err(|source| StoreError::Query {
                operation: "insert_parent_fact_for_task_type_check",
                source,
            })?;
        assert_eq!(inserted_fact, 1);
        tx.execute(
            "INSERT INTO board_fact_task_type (entry_row_id, fact_index, task_id, task_type)
             VALUES (?1, 99, 41, 'invalid_kind');",
            params![entry_row_id],
        )
        .map_err(|source| StoreError::Query {
            operation: "invalid_task_type_insert",
            source,
        })
    });
    assert!(matches!(
        invalid_insert,
        Err(StoreError::Query {
            source: rusqlite::Error::SqliteFailure(err, _),
            ..
        }) if err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_CHECK
    ));

    let updated = store.update_task(
        TaskId::new(41),
        &TaskPatch {
            task_type: Some(TaskType::Bug),
            ..TaskPatch::default()
        },
        None,
    )?;
    assert_eq!(updated.task_type, TaskType::Bug);
    Ok(())
}

#[test]
fn task_type_persists_independently_on_parents_and_subtasks_and_records_event_diff()
-> Result<(), TrackTestError> {
    let dir = TempDirGuard::new("beamshift-task-type-crud")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-types")?;

    let default_task = store.create_task(&new_top_task(&project_id, "Default task", None), None)?;
    assert_eq!(default_task.task_type, TaskType::Todo);

    let feature_parent = store.create_task(
        &NewTask {
            task_type: Some(TaskType::Feature),
            ..new_top_task(&project_id, "Feature parent", Some(TaskStatus::InProgress))
        },
        None,
    )?;
    assert_eq!(feature_parent.task_type, TaskType::Feature);

    let default_sub = store.create_task(
        &new_subtask(&project_id, feature_parent.id, "Default subtask"),
        None,
    )?;
    assert_eq!(default_sub.task_type, TaskType::Todo);

    let bug_sub = store.create_task(
        &NewTask {
            task_type: Some(TaskType::Bug),
            ..new_subtask(&project_id, feature_parent.id, "Bug subtask")
        },
        None,
    )?;
    assert_eq!(bug_sub.task_type, TaskType::Bug);

    let cursor_before = store.latest_board_event_cursor(&project_id)?;
    let updated_parent = store.update_task(
        feature_parent.id,
        &TaskPatch {
            task_type: Some(TaskType::Research),
            ..TaskPatch::default()
        },
        None,
    )?;
    assert_eq!(updated_parent.task_type, TaskType::Research);

    let reloaded_bug_sub = store
        .get_task(bug_sub.id)?
        .ok_or(TrackTestError::MissingTask(bug_sub.id))?;
    assert_eq!(reloaded_bug_sub.task_type, TaskType::Bug);

    let updated_sub = store.update_task(
        bug_sub.id,
        &TaskPatch {
            task_type: Some(TaskType::Chore),
            ..TaskPatch::default()
        },
        None,
    )?;
    assert_eq!(updated_sub.task_type, TaskType::Chore);

    let events = store.list_board_events_since(&project_id, cursor_before, 10)?;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].kind, BoardEventKind::TaskUpdated);
    assert!(events[0].summary.contains("type: feature -> research"));
    assert_eq!(events[1].kind, BoardEventKind::TaskUpdated);
    assert!(events[1].summary.contains("type: bug -> chore"));

    let board = store.load_board(&project_id)?;
    let loaded_types: Vec<(TaskId, TaskType)> = board
        .tasks
        .iter()
        .map(|task| (task.id, task.task_type))
        .collect();
    assert_eq!(
        loaded_types,
        vec![
            (default_task.id, TaskType::Todo),
            (feature_parent.id, TaskType::Research),
            (default_sub.id, TaskType::Todo),
            (bug_sub.id, TaskType::Chore),
        ]
    );
    Ok(())
}

fn role_transition_guard(project_id: &ProjectId, role: McpRole, jti: &str) -> TaskWriteGuard {
    McpPrincipal::for_role(
        jti.to_owned(),
        McpSubject::ManagerConversation(ConversationId::new(1)),
        project_id.clone(),
        role,
        String::from("Agent"),
    )
    .task_write_guard(true)
}

#[test]
fn project_manager_guard_shelves_top_level_ready_and_in_progress_and_pauses_subtasks()
-> Result<(), TrackTestError> {
    let dir = TempDirGuard::new("beamshift-pm-shelve-ok")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-pm-shelve-ok")?;
    let pm_guard = role_transition_guard(&project_id, McpRole::ProjectManager, "jti-pm");

    let ready_top = store.create_task(
        &new_top_task(&project_id, "Ready Top", Some(TaskStatus::Ready)),
        None,
    )?;
    let in_progress_parent = store.create_task(
        &new_top_task(&project_id, "Active Parent", Some(TaskStatus::InProgress)),
        None,
    )?;
    let active_sub = store.create_task(
        &new_subtask(&project_id, in_progress_parent.id, "Active Sub"),
        None,
    )?;
    let started_sub = store.update_task(
        active_sub.id,
        &TaskPatch {
            status: Some(TaskStatus::InProgress),
            ..TaskPatch::default()
        },
        None,
    )?;
    assert_eq!(started_sub.status, TaskStatus::InProgress);

    let shelved_ready = store.update_task(
        ready_top.id,
        &TaskPatch {
            status: Some(TaskStatus::Recorded),
            ..TaskPatch::default()
        },
        Some(&pm_guard),
    )?;
    assert_eq!(shelved_ready.status, TaskStatus::Recorded);
    assert_eq!(shelved_ready.stored_status, Some(TaskStatus::Recorded));

    let shelved_parent = store.update_task(
        in_progress_parent.id,
        &TaskPatch {
            status: Some(TaskStatus::Recorded),
            ..TaskPatch::default()
        },
        Some(&pm_guard),
    )?;
    assert_eq!(shelved_parent.status, TaskStatus::Recorded);

    let paused_sub = store
        .get_task(active_sub.id)?
        .ok_or(TrackTestError::MissingTask(active_sub.id))?;
    assert_eq!(paused_sub.status, TaskStatus::Recorded);
    assert_eq!(paused_sub.stored_status, Some(TaskStatus::InProgress));
    assert!(paused_sub.paused_by_parent);

    for target in [
        TaskStatus::Ready,
        TaskStatus::InProgress,
        TaskStatus::InReview,
        TaskStatus::Done,
    ] {
        assert!(matches!(
            store.update_task(
                shelved_ready.id,
                &TaskPatch {
                    status: Some(target),
                    ..TaskPatch::default()
                },
                Some(&pm_guard),
            ),
            Err(StoreError::TaskWriteRefused(
                TaskWriteRefusal::StatusTransitionNotAllowed {
                    from: TaskStatus::Recorded,
                    to,
                    ..
                }
            )) if to == target
        ));
    }
    Ok(())
}

#[test]
fn task_write_guard_rejects_disallowed_shelving_and_recorded_reparenting()
-> Result<(), TrackTestError> {
    let dir = TempDirGuard::new("beamshift-pm-shelve-deny")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-pm-shelve-deny")?;
    let pm_guard = role_transition_guard(&project_id, McpRole::ProjectManager, "jti-pm");
    let manual_guard = role_transition_guard(&project_id, McpRole::ManualSession, "jti-manual");
    let orch_guard = role_transition_guard(&project_id, McpRole::OrchestratedAgent, "jti-orch");

    let ready_top = store.create_task(
        &new_top_task(&project_id, "Ready Top", Some(TaskStatus::Ready)),
        None,
    )?;
    let in_progress_parent = store.create_task(
        &new_top_task(&project_id, "Active Parent", Some(TaskStatus::InProgress)),
        None,
    )?;
    let active_sub = store.create_task(
        &new_subtask(&project_id, in_progress_parent.id, "Active Sub"),
        None,
    )?;
    let started_sub = store.update_task(
        active_sub.id,
        &TaskPatch {
            status: Some(TaskStatus::InProgress),
            ..TaskPatch::default()
        },
        None,
    )?;
    assert_eq!(started_sub.status, TaskStatus::InProgress);
    let in_review_top = store.create_task(
        &new_top_task(&project_id, "In Review Top", Some(TaskStatus::InReview)),
        None,
    )?;
    let done_top = store.create_task(
        &new_top_task(&project_id, "Done Top", Some(TaskStatus::Done)),
        None,
    )?;
    let recorded_parent = store.create_task(
        &new_top_task(&project_id, "Recorded Parent", Some(TaskStatus::Recorded)),
        None,
    )?;
    let orch_ready = store.create_task(
        &NewTask {
            track: Some(TaskTrack::Orchestrated),
            ..new_top_task(&project_id, "Orch Ready", Some(TaskStatus::Ready))
        },
        None,
    )?;

    let shelve_patch = TaskPatch {
        status: Some(TaskStatus::Recorded),
        ..TaskPatch::default()
    };
    for (task_id, guard, expected_from) in [
        (active_sub.id, &pm_guard, TaskStatus::InProgress),
        (in_review_top.id, &pm_guard, TaskStatus::InReview),
        (done_top.id, &pm_guard, TaskStatus::Done),
        (ready_top.id, &manual_guard, TaskStatus::Ready),
        (orch_ready.id, &orch_guard, TaskStatus::Ready),
    ] {
        assert!(matches!(
            store.update_task(task_id, &shelve_patch, Some(guard)),
            Err(StoreError::TaskWriteRefused(
                TaskWriteRefusal::StatusTransitionNotAllowed {
                    from,
                    to: TaskStatus::Recorded,
                    ..
                }
            )) if from == expected_from
        ));
    }

    let reparent_into_recorded = TaskPatch {
        parent_task_id: FieldPatch::Set(recorded_parent.id),
        ..TaskPatch::default()
    };
    assert!(matches!(
        store.update_task(in_review_top.id, &reparent_into_recorded, Some(&pm_guard)),
        Err(StoreError::TaskWriteRefused(
            TaskWriteRefusal::StatusTransitionNotAllowed {
                from: TaskStatus::InReview,
                to: TaskStatus::Recorded,
                ..
            }
        ))
    ));
    assert!(matches!(
        store.update_task(done_top.id, &reparent_into_recorded, Some(&pm_guard)),
        Err(StoreError::TaskWriteRefused(
            TaskWriteRefusal::StatusNotAllowed {
                status: TaskStatus::Done,
                ..
            }
        ))
    ));
    Ok(())
}

#[test]
fn recorded_reparent_guard_allows_status_preserving_moves() -> Result<(), TrackTestError> {
    let dir = TempDirGuard::new("beamshift-recorded-reparent-ok")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-recorded-reparent-ok")?;
    let pm_guard = role_transition_guard(&project_id, McpRole::ProjectManager, "jti-pm");
    let manual_guard = role_transition_guard(&project_id, McpRole::ManualSession, "jti-manual");

    let recorded_parent_a = store.create_task(
        &new_top_task(&project_id, "Recorded Parent A", Some(TaskStatus::Recorded)),
        None,
    )?;
    let recorded_parent_b = store.create_task(
        &new_top_task(&project_id, "Recorded Parent B", Some(TaskStatus::Recorded)),
        None,
    )?;
    let recorded_top = store.create_task(
        &new_top_task(&project_id, "Recorded Top", Some(TaskStatus::Recorded)),
        None,
    )?;

    let nested = store.update_task(
        recorded_top.id,
        &TaskPatch {
            parent_task_id: FieldPatch::Set(recorded_parent_a.id),
            ..TaskPatch::default()
        },
        Some(&pm_guard),
    )?;
    assert_eq!(nested.parent_task_id, Some(recorded_parent_a.id));
    assert_eq!(nested.status, TaskStatus::Recorded);
    assert_eq!(nested.stored_status, None);
    assert!(!nested.paused_by_parent);

    let moved = store.update_task(
        recorded_top.id,
        &TaskPatch {
            parent_task_id: FieldPatch::Set(recorded_parent_b.id),
            ..TaskPatch::default()
        },
        Some(&pm_guard),
    )?;
    assert_eq!(moved.parent_task_id, Some(recorded_parent_b.id));
    assert_eq!(moved.status, TaskStatus::Recorded);
    assert_eq!(moved.stored_status, None);
    assert!(!moved.paused_by_parent);

    let promoted = store.update_task(
        recorded_top.id,
        &TaskPatch {
            parent_task_id: FieldPatch::Clear,
            ..TaskPatch::default()
        },
        Some(&pm_guard),
    )?;
    assert_eq!(promoted.parent_task_id, None);
    assert_eq!(promoted.status, TaskStatus::Recorded);
    assert_eq!(promoted.stored_status, None);
    assert!(!promoted.paused_by_parent);

    let manual_nested = store.update_task(
        recorded_top.id,
        &TaskPatch {
            parent_task_id: FieldPatch::Set(recorded_parent_a.id),
            ..TaskPatch::default()
        },
        Some(&manual_guard),
    )?;
    assert_eq!(manual_nested.parent_task_id, Some(recorded_parent_a.id));
    assert_eq!(manual_nested.status, TaskStatus::Recorded);
    assert_eq!(manual_nested.stored_status, None);
    assert!(!manual_nested.paused_by_parent);
    Ok(())
}

fn reparent_patch(parent_task_id: FieldPatch<TaskId>) -> TaskPatch {
    TaskPatch {
        parent_task_id,
        ..TaskPatch::default()
    }
}

#[test]
fn recorded_reparent_guard_blocks_promotion_and_explicit_status_bypasses()
-> Result<(), TrackTestError> {
    let dir = TempDirGuard::new("beamshift-recorded-reparent-deny")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-recorded-reparent-deny")?;
    let pm_guard = role_transition_guard(&project_id, McpRole::ProjectManager, "jti-pm");

    let recorded_parent = store.create_task(
        &new_top_task(&project_id, "Recorded Parent", Some(TaskStatus::Recorded)),
        None,
    )?;
    let ready_parent = store.create_task(
        &new_top_task(&project_id, "Ready Parent", Some(TaskStatus::Ready)),
        None,
    )?;
    let in_progress_parent = store.create_task(
        &new_top_task(
            &project_id,
            "In Progress Parent",
            Some(TaskStatus::InProgress),
        ),
        None,
    )?;
    let recorded_top = store.create_task(
        &new_top_task(&project_id, "Recorded Top", Some(TaskStatus::Recorded)),
        None,
    )?;

    for active_parent in [ready_parent.id, in_progress_parent.id] {
        assert!(matches!(
            store.update_task(
                recorded_top.id,
                &reparent_patch(FieldPatch::Set(active_parent)),
                Some(&pm_guard),
            ),
            Err(StoreError::TaskWriteRefused(
                TaskWriteRefusal::StatusTransitionNotAllowed {
                    from: TaskStatus::Recorded,
                    to: TaskStatus::Ready,
                    ..
                }
            ))
        ));
    }

    assert!(matches!(
        store.update_task(
            recorded_top.id,
            &TaskPatch {
                parent_task_id: FieldPatch::Set(recorded_parent.id),
                status: Some(TaskStatus::Recorded),
                ..TaskPatch::default()
            },
            Some(&pm_guard),
        ),
        Err(StoreError::TaskWriteRefused(
            TaskWriteRefusal::StatusTransitionNotAllowed {
                from: TaskStatus::Recorded,
                to: TaskStatus::Recorded,
                ..
            }
        ))
    ));
    Ok(())
}

#[test]
fn recorded_reparent_guard_blocks_unauthorized_role_and_disallowed_track_change()
-> Result<(), TrackTestError> {
    let dir = TempDirGuard::new("beamshift-recorded-reparent-scope")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-recorded-reparent-scope")?;
    let mut no_track_change_guard =
        role_transition_guard(&project_id, McpRole::ProjectManager, "jti-pm");
    no_track_change_guard.allow_track_change = false;
    let orch_guard = role_transition_guard(&project_id, McpRole::OrchestratedAgent, "jti-orch");

    let recorded_orch_parent = store.create_task(
        &NewTask {
            track: Some(TaskTrack::Orchestrated),
            ..new_top_task(
                &project_id,
                "Recorded Orch Parent",
                Some(TaskStatus::Recorded),
            )
        },
        None,
    )?;
    let recorded_top = store.create_task(
        &new_top_task(&project_id, "Recorded Top", Some(TaskStatus::Recorded)),
        None,
    )?;
    let recorded_orch_top = store.create_task(
        &NewTask {
            track: Some(TaskTrack::Orchestrated),
            ..new_top_task(&project_id, "Recorded Orch Top", Some(TaskStatus::Recorded))
        },
        None,
    )?;

    assert!(matches!(
        store.update_task(
            recorded_orch_top.id,
            &reparent_patch(FieldPatch::Set(recorded_orch_parent.id)),
            Some(&orch_guard),
        ),
        Err(StoreError::TaskWriteRefused(
            TaskWriteRefusal::StatusNotAllowed {
                status: TaskStatus::Recorded,
                ..
            }
        ))
    ));
    assert!(matches!(
        store.update_task(
            recorded_top.id,
            &reparent_patch(FieldPatch::Set(recorded_orch_parent.id)),
            Some(&no_track_change_guard),
        ),
        Err(StoreError::TaskWriteRefused(
            TaskWriteRefusal::TrackChangeNotAllowed {
                from: TaskTrack::Manual,
                to: TaskTrack::Orchestrated,
                ..
            }
        ))
    ));
    Ok(())
}

#[test]
fn recorded_reparent_guard_blocks_moving_or_promoting_paused_subtasks() -> Result<(), TrackTestError>
{
    let dir = TempDirGuard::new("beamshift-recorded-reparent-paused")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-recorded-reparent-paused")?;
    let pm_guard = role_transition_guard(&project_id, McpRole::ProjectManager, "jti-pm");

    let recorded_parent = store.create_task(
        &new_top_task(&project_id, "Recorded Parent", Some(TaskStatus::Recorded)),
        None,
    )?;
    let active_parent = store.create_task(
        &new_top_task(&project_id, "Active Parent", Some(TaskStatus::InProgress)),
        None,
    )?;
    let paused_sub = store.create_task(
        &new_subtask(&project_id, active_parent.id, "Paused Sub"),
        None,
    )?;
    let started_sub = store.update_task(
        paused_sub.id,
        &TaskPatch {
            status: Some(TaskStatus::InProgress),
            ..TaskPatch::default()
        },
        None,
    )?;
    assert_eq!(started_sub.status, TaskStatus::InProgress);
    let shelved_parent = store.update_task(
        active_parent.id,
        &TaskPatch {
            status: Some(TaskStatus::Recorded),
            ..TaskPatch::default()
        },
        None,
    )?;
    assert_eq!(shelved_parent.status, TaskStatus::Recorded);

    for patch in [
        TaskPatch {
            parent_task_id: FieldPatch::Clear,
            ..TaskPatch::default()
        },
        TaskPatch {
            parent_task_id: FieldPatch::Set(recorded_parent.id),
            ..TaskPatch::default()
        },
    ] {
        assert!(matches!(
            store.update_task(paused_sub.id, &patch, Some(&pm_guard)),
            Err(StoreError::TaskWriteRefused(
                TaskWriteRefusal::StatusNotAllowed {
                    status: TaskStatus::Recorded,
                    ..
                }
            ))
        ));
    }
    Ok(())
}

#[test]
fn empty_task_title_renders_untitled_in_board_event_summaries() -> Result<(), TrackTestError> {
    let dir = TempDirGuard::new("beamshift-untitled-events")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-untitled-events")?;

    let created = store.create_task(
        &new_top_task(&project_id, "", Some(TaskStatus::Recorded)),
        None,
    )?;
    let updated = store.update_task(
        created.id,
        &TaskPatch {
            description: Some(String::from("Draft notes")),
            ..TaskPatch::default()
        },
        None,
    )?;
    assert_eq!(updated.title, "");
    let moved = store.update_task(
        created.id,
        &TaskPatch {
            status: Some(TaskStatus::Ready),
            ..TaskPatch::default()
        },
        None,
    )?;
    assert_eq!(moved.status, TaskStatus::Ready);
    let deleted = store.delete_task(created.id)?;
    assert!(deleted);

    let events = store.list_board_events_since(&project_id, 0, 20)?;
    let summaries: Vec<&str> = events.iter().map(|event| event.summary.as_str()).collect();
    assert_eq!(
        summaries,
        vec![
            format!("Created {} (untitled) (recorded)", created.id.display_key()),
            format!("Updated {} (untitled)", created.id.display_key()),
            format!(
                "Moved {} (untitled) from recorded to ready",
                created.id.display_key()
            ),
            format!("Deleted {} (untitled)", created.id.display_key()),
        ]
    );
    Ok(())
}

#[test]
fn deleting_subtask_and_reparenting_older_task_preserve_stable_subtask_keys()
-> Result<(), TrackTestError> {
    let dir = TempDirGuard::new("beamshift-stable-subtask-keys")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-stable-keys")?;

    let older_task = store.create_task(
        &new_top_task(&project_id, "Older standalone", Some(TaskStatus::Recorded)),
        None,
    )?;
    let parent = store.create_task(
        &new_top_task(&project_id, "Parent", Some(TaskStatus::InProgress)),
        None,
    )?;
    let sub1 = store.create_task(&new_subtask(&project_id, parent.id, "Sub 1"), None)?;
    let sub2 = store.create_task(&new_subtask(&project_id, parent.id, "Sub 2"), None)?;
    let sub3 = store.create_task(&new_subtask(&project_id, parent.id, "Sub 3"), None)?;
    let sub4 = store.create_task(&new_subtask(&project_id, parent.id, "Sub 4"), None)?;
    let sub5 = store.create_task(&new_subtask(&project_id, parent.id, "Sub 5"), None)?;

    assert!(older_task.id < sub1.id);
    assert_eq!(sub1.display_key(), format!("#{}.1", parent.id));
    assert_eq!(sub2.display_key(), format!("#{}.2", parent.id));
    assert_eq!(sub3.display_key(), format!("#{}.3", parent.id));
    assert_eq!(sub4.display_key(), format!("#{}.4", parent.id));
    assert_eq!(sub5.display_key(), format!("#{}.5", parent.id));

    assert!(store.delete_task(sub3.id)?);

    let board_after_delete = store.load_board(&project_id)?;
    let key_of = |board: &beamshift_core::board::ProjectBoard, id: TaskId| {
        board
            .tasks
            .iter()
            .find(|task| task.id == id)
            .map(Task::display_key)
    };
    assert_eq!(
        key_of(&board_after_delete, sub1.id).as_deref(),
        Some(format!("#{}.1", parent.id).as_str())
    );
    assert_eq!(
        key_of(&board_after_delete, sub2.id).as_deref(),
        Some(format!("#{}.2", parent.id).as_str())
    );
    assert_eq!(key_of(&board_after_delete, sub3.id), None);
    assert_eq!(
        key_of(&board_after_delete, sub4.id).as_deref(),
        Some(format!("#{}.4", parent.id).as_str())
    );
    assert_eq!(
        key_of(&board_after_delete, sub5.id).as_deref(),
        Some(format!("#{}.5", parent.id).as_str())
    );

    let reparented = set_parent(&store, older_task.id, FieldPatch::Set(parent.id))?;
    assert_eq!(reparented.display_key(), format!("#{}.6", parent.id));

    let board_after_reparent = store.load_board(&project_id)?;
    assert_eq!(
        key_of(&board_after_reparent, sub1.id).as_deref(),
        Some(format!("#{}.1", parent.id).as_str())
    );
    assert_eq!(
        key_of(&board_after_reparent, sub2.id).as_deref(),
        Some(format!("#{}.2", parent.id).as_str())
    );
    assert_eq!(
        key_of(&board_after_reparent, sub4.id).as_deref(),
        Some(format!("#{}.4", parent.id).as_str())
    );
    assert_eq!(
        key_of(&board_after_reparent, sub5.id).as_deref(),
        Some(format!("#{}.5", parent.id).as_str())
    );
    assert_eq!(
        key_of(&board_after_reparent, older_task.id).as_deref(),
        Some(format!("#{}.6", parent.id).as_str())
    );
    Ok(())
}
