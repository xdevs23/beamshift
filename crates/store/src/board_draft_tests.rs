// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use beamshift_core::board::{
    BoardStore, MilestoneId, NewMilestone, NewTask, TaskId, TaskStatus, TaskTrack,
};
use beamshift_core::board_draft::{
    DraftDecision, DraftDecisionAction, DraftId, DraftKind, DraftSlug, DraftStatus, DraftTarget,
    NewBoardDraft, PendingDraftRejectionRef, StoredDraftStatus,
};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::ledger::{
    BlockPayload, BoardNotificationAppendOutcome, BoardNotificationCursorUpdate, ConversationId,
    LedgerStore, NewBlock, StatusKind,
};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::store::{Database, SchemaVersion};
use rusqlite::Connection;
use uuid::Uuid;

use crate::{SqliteStore, StoreError, apply_migrations, configure_connection, migrations};

#[derive(Debug)]
enum DraftTestError {
    Io(io::Error),
    Store(StoreError),
    Sqlite(rusqlite::Error),
    Draft(beamshift_core::board_draft::BoardDraftRejection),
    MissingDraft(DraftId),
}

impl fmt::Display for DraftTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::Sqlite(err) => err.fmt(formatter),
            Self::Draft(err) => err.fmt(formatter),
            Self::MissingDraft(id) => write!(formatter, "missing draft {}", id.as_i64()),
        }
    }
}

impl Error for DraftTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::Sqlite(err) => Some(err),
            Self::Draft(err) => Some(err),
            Self::MissingDraft(_) => None,
        }
    }
}

impl From<io::Error> for DraftTestError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StoreError> for DraftTestError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<rusqlite::Error> for DraftTestError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sqlite(err)
    }
}

impl From<beamshift_core::board_draft::BoardDraftRejection> for DraftTestError {
    fn from(err: beamshift_core::board_draft::BoardDraftRejection) -> Self {
        Self::Draft(err)
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, DraftTestError> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path)
            && err.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.path.display(), %err, "failed to clean test directory");
        }
    }
}

fn create_project(store: &SqliteStore, dir: &Path, id: &str) -> Result<ProjectId, DraftTestError> {
    let project_id = ProjectId::new(id);
    let root = dir.join(id);
    fs::create_dir_all(&root)?;
    let project = store.create_project(&NewProject {
        id: project_id.clone(),
        name: id.to_owned(),
        root_path: root.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(project.id, project_id);
    Ok(project_id)
}

fn seed_v29_drafts_db(db_path: &Path) -> Result<(), DraftTestError> {
    let mut conn = Connection::open(db_path)?;
    configure_connection(&conn)?;
    let pre_v30: Vec<_> = migrations::MIGRATIONS
        .iter()
        .filter(|migration| migration.version < SchemaVersion::new(30))
        .copied()
        .collect();
    apply_migrations(&mut conn, &pre_v30, &crate::build_permission_registry()?)?;

    let statements = [
        "INSERT INTO projects (id, name, root_path, created_at, updated_at)
         VALUES ('proj-a', 'Project A', '/tmp/proj-a', 1, 1);",
        "INSERT INTO projects (id, name, root_path, created_at, updated_at)
         VALUES ('proj-b', 'Project B', '/tmp/proj-b', 1, 1);",
        "INSERT INTO conversations
            (id, project_id, parent_id, inherited_block_count, last_processed_block_id, created_at,
             conversation_kind, owner_conversation_id)
         VALUES (10, 'proj-a', NULL, 0, 0, 1, 'manager', NULL);",
        "INSERT INTO conversations
            (id, project_id, parent_id, inherited_block_count, last_processed_block_id, created_at,
             conversation_kind, owner_conversation_id)
         VALUES (11, 'proj-a', NULL, 0, 0, 1, 'manager', NULL);",
        "INSERT INTO conversations
            (id, project_id, parent_id, inherited_block_count, last_processed_block_id, created_at,
             conversation_kind, owner_conversation_id)
         VALUES (20, 'proj-b', NULL, 0, 0, 1, 'manager', NULL);",
        "INSERT INTO conversations
            (id, project_id, parent_id, inherited_block_count, last_processed_block_id, created_at,
             conversation_kind, owner_conversation_id)
         VALUES (30, 'proj-a', NULL, 0, 0, 1, 'subagent', 10);",
        "INSERT INTO milestones (id, project_id, title, description, created_at, updated_at)
         VALUES (1, 'proj-a', 'M1', '', 1, 1);",
        "INSERT INTO tasks
            (id, project_id, parent_task_id, milestone_id, title, description, status, track, created_at, updated_at)
         VALUES (100, 'proj-a', NULL, 1, 'Task in milestone', '', 'in_progress', 'manual', 1, 1);",
        "INSERT INTO board_drafts
            (id, project_id, task_id, milestone_id, kind, title, file_path, author, status, feedback, created_at, updated_at, decided_at)
         VALUES (1, 'proj-a', 100, NULL, 'design', 'Task draft', 'a.html', 'PM', 'waiting', '', 1000, 1000, NULL);",
        "INSERT INTO board_events
            (project_id, task_id, milestone_id, track, kind, actor_kind, actor_label, actor_subject, summary, created_at)
         VALUES ('proj-a', 100, 1, 'manual', 'draft_attached', 'agent', 'Project Manager', 'manager:10', 'Attached design draft \"Task draft\" to #100', 1000);",
        "INSERT INTO board_drafts
            (id, project_id, task_id, milestone_id, kind, title, file_path, author, status, feedback, created_at, updated_at, decided_at)
         VALUES (2, 'proj-a', NULL, 1, 'technical', 'Milestone draft', 'm.md', 'PM', 'waiting', '', 2000, 2000, NULL);",
        "INSERT INTO board_events
            (project_id, task_id, milestone_id, track, kind, actor_kind, actor_label, actor_subject, summary, created_at)
         VALUES ('proj-a', NULL, 1, NULL, 'draft_attached', 'agent', 'Project Manager', 'manager:10', 'Attached technical draft \"Milestone draft\" to M1', 2000);",
        "INSERT INTO board_drafts
            (id, project_id, task_id, milestone_id, kind, title, file_path, author, status, feedback, created_at, updated_at, decided_at)
         VALUES (3, 'proj-a', 100, NULL, 'design', 'User draft', 'u.html', 'User', 'waiting', '', 3000, 3000, NULL);",
        "INSERT INTO board_events
            (project_id, task_id, milestone_id, track, kind, actor_kind, actor_label, actor_subject, summary, created_at)
         VALUES ('proj-a', 100, 1, 'manual', 'draft_attached', 'user', 'User', NULL, 'Attached design draft \"User draft\" to #100', 3000);",
        "INSERT INTO board_drafts
            (id, project_id, task_id, milestone_id, kind, title, file_path, author, status, feedback, created_at, updated_at, decided_at)
         VALUES (4, 'proj-a', 100, NULL, 'design', 'Cross-project draft', 'x.html', 'PM', 'waiting', '', 4000, 4000, NULL);",
        "INSERT INTO board_events
            (project_id, task_id, milestone_id, track, kind, actor_kind, actor_label, actor_subject, summary, created_at)
         VALUES ('proj-a', 100, 1, 'manual', 'draft_attached', 'agent', 'Project Manager', 'manager:20', 'Attached design draft \"Cross-project draft\" to #100', 4000);",
        "INSERT INTO board_drafts
            (id, project_id, task_id, milestone_id, kind, title, file_path, author, status, feedback, created_at, updated_at, decided_at)
         VALUES (5, 'proj-a', 100, NULL, 'design', 'Subagent draft', 's.html', 'Sub', 'waiting', '', 5000, 5000, NULL);",
        "INSERT INTO board_events
            (project_id, task_id, milestone_id, track, kind, actor_kind, actor_label, actor_subject, summary, created_at)
         VALUES ('proj-a', 100, 1, 'manual', 'draft_attached', 'agent', 'Sub', 'manager:30', 'Attached design draft \"Subagent draft\" to #100', 5000);",
        "INSERT INTO board_drafts
            (id, project_id, task_id, milestone_id, kind, title, file_path, author, status, feedback, created_at, updated_at, decided_at)
         VALUES (6, 'proj-a', 100, NULL, 'design', 'Deleted conv draft', 'd.html', 'PM', 'waiting', '', 6000, 6000, NULL);",
        "INSERT INTO board_events
            (project_id, task_id, milestone_id, track, kind, actor_kind, actor_label, actor_subject, summary, created_at)
         VALUES ('proj-a', 100, 1, 'manual', 'draft_attached', 'agent', 'Project Manager', 'manager:999', 'Attached design draft \"Deleted conv draft\" to #100', 6000);",
        "INSERT INTO board_drafts
            (id, project_id, task_id, milestone_id, kind, title, file_path, author, status, feedback, created_at, updated_at, decided_at)
         VALUES (7, 'proj-a', 100, NULL, 'design', 'Hero', 'h1.html', 'PM', 'waiting', '', 7000, 7000, NULL);",
        "INSERT INTO board_events
            (project_id, task_id, milestone_id, track, kind, actor_kind, actor_label, actor_subject, summary, created_at)
         VALUES ('proj-a', 100, 1, 'manual', 'draft_attached', 'agent', 'Project Manager', 'manager:10', 'Attached design draft \"Hero\" to #100', 7000);",
        "INSERT INTO board_drafts
            (id, project_id, task_id, milestone_id, kind, title, file_path, author, status, feedback, created_at, updated_at, decided_at)
         VALUES (8, 'proj-a', 100, NULL, 'design', 'Hero section', 'h2.html', 'PM', 'waiting', '', 7000, 7000, NULL);",
        "INSERT INTO board_events
            (project_id, task_id, milestone_id, track, kind, actor_kind, actor_label, actor_subject, summary, created_at)
         VALUES ('proj-a', 100, 1, 'manual', 'draft_attached', 'agent', 'Project Manager', 'manager:11', 'Attached design draft \"Hero section\" to #100', 7000);",
        "INSERT INTO board_drafts
            (id, project_id, task_id, milestone_id, kind, title, file_path, author, status, feedback, created_at, updated_at, decided_at)
         VALUES (9, 'proj-a', 100, NULL, 'design', 'User same ms', 'u2.html', 'User', 'waiting', '', 7000, 7000, NULL);",
        "INSERT INTO board_events
            (project_id, task_id, milestone_id, track, kind, actor_kind, actor_label, actor_subject, summary, created_at)
         VALUES ('proj-a', 100, 1, 'manual', 'draft_attached', 'user', 'User', NULL, 'Attached design draft \"User same ms\" to #100', 7000);",
        "INSERT INTO board_drafts
            (id, project_id, task_id, milestone_id, kind, title, file_path, author, status, feedback, created_at, updated_at, decided_at)
         VALUES (10, 'proj-a', 100, NULL, 'technical', '0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789-extra', 'long.md', 'PM', 'waiting', '', 8000, 8000, NULL);",
        "INSERT INTO board_events
            (project_id, task_id, milestone_id, track, kind, actor_kind, actor_label, actor_subject, summary, created_at)
         VALUES ('proj-a', 100, 1, 'manual', 'draft_attached', 'agent', 'Project Manager', 'manager:11', 'Attached technical draft \"0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789...\" to #100', 8000);",
    ];
    for sql in statements {
        assert_eq!(conn.execute(sql, [])?, 1);
    }
    Ok(())
}

#[test]
fn migration_30_backfills_matching_manager_drafts_and_ignores_invalid_or_cross_project_rows()
-> Result<(), DraftTestError> {
    let dir = TempDirGuard::new("beamshift-m30-backfill")?;
    let db_path = dir.path.join("state.db");
    seed_v29_drafts_db(&db_path)?;

    let store = SqliteStore::open(&dir.path)?;
    let status = store.status()?;
    assert_eq!(status.schema_version, SchemaVersion::new(67));
    assert!(status.foreign_keys_enabled);

    let expected = [
        (1, Some(ConversationId::new(10))),
        (2, Some(ConversationId::new(10))),
        (3, None),
        (4, None),
        (5, None),
        (6, None),
        (7, Some(ConversationId::new(10))),
        (8, Some(ConversationId::new(11))),
        (9, None),
        (10, Some(ConversationId::new(11))),
    ];
    for (id, expected_conv) in expected {
        let draft_id = DraftId::new(id);
        let draft = store
            .get_board_draft(draft_id)?
            .ok_or(DraftTestError::MissingDraft(draft_id))?;
        assert_eq!(draft.last_touched_conversation_id, expected_conv);
    }

    assert!(
        store
            .list_pending_draft_rejection_conversations()?
            .is_empty()
    );
    Ok(())
}

fn create_task(
    store: &SqliteStore,
    project_id: &ProjectId,
    milestone_id: Option<MilestoneId>,
    title: &str,
) -> Result<TaskId, DraftTestError> {
    let task = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id,
            title: title.to_owned(),
            description: String::new(),
            status: Some(TaskStatus::InProgress),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        None,
    )?;
    Ok(task.id)
}

fn attach_draft(
    store: &SqliteStore,
    target: DraftTarget,
    kind: DraftKind,
    title: &str,
    path: &str,
    touched_by: Option<ConversationId>,
) -> Result<beamshift_core::board_draft::BoardDraft, DraftTestError> {
    let mut input = NewBoardDraft::new(kind, title, path, "PM")?;
    if let Some(conv_id) = touched_by {
        input = input.with_touched_conversation(conv_id);
    }
    Ok(store.create_board_draft(target, &input, &BoardEventActor::user())?)
}

fn decide_draft(
    store: &SqliteStore,
    draft_id: DraftId,
    action: DraftDecisionAction,
    feedback: &str,
) -> Result<beamshift_core::board_draft::BoardDraft, DraftTestError> {
    Ok(store.decide_board_draft(draft_id, &DraftDecision::new(action, feedback)?)?)
}

fn rejection_block(seq: i64, markdown: &str) -> NewBlock {
    NewBlock::visible(BlockPayload::BoardNotification {
        from_cursor: seq - 1,
        to_cursor: seq,
        event_count: 1,
        markdown: markdown.to_owned(),
        delivered_at: 1_765_829_100_000,
    })
}

fn try_append_rejection(
    store: &SqliteStore,
    conv_id: ConversationId,
    draft_id: DraftId,
    event_seq: i64,
    markdown: &str,
    skip_if_stopped: bool,
) -> Result<BoardNotificationAppendOutcome, DraftTestError> {
    let block = rejection_block(event_seq, markdown);
    let rejection = PendingDraftRejectionRef {
        draft_id,
        event_seq,
    };
    Ok(store.try_append_board_notification(
        conv_id,
        BoardNotificationCursorUpdate::Unchanged,
        &[rejection],
        &block,
        skip_if_stopped,
    )?)
}

#[test]
fn rejecting_unowned_draft_does_not_queue_notification() -> Result<(), DraftTestError> {
    let dir = TempDirGuard::new("beamshift-draft-unowned")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, &dir.path, "proj-unowned")?;
    let conv = store.create_conversation(&project_id)?;
    let task_id = create_task(&store, &project_id, None, "UI task")?;

    let ui_draft = attach_draft(
        &store,
        DraftTarget::Task(task_id),
        DraftKind::Design,
        "UI attached",
        "ui.html",
        None,
    )?;
    assert_eq!(ui_draft.last_touched_conversation_id, None);
    let ui_decided = decide_draft(
        &store,
        ui_draft.id,
        DraftDecisionAction::Reject,
        "Unowned feedback",
    )?;
    assert_eq!(ui_decided.status, DraftStatus::Rejected);
    assert!(
        store
            .list_pending_draft_rejection_conversations()?
            .is_empty()
    );
    assert!(
        store
            .list_pending_draft_rejections_for_conversation(conv.id)?
            .is_empty()
    );
    Ok(())
}

#[test]
fn rejecting_draft_queues_pending_notification_and_approve_or_dismiss_clears_it()
-> Result<(), DraftTestError> {
    let dir = TempDirGuard::new("beamshift-draft-reject-queue")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, &dir.path, "proj-reject")?;
    let first_conv = store.create_conversation(&project_id)?;
    let second_conv = store.create_conversation(&project_id)?;
    assert!(first_conv.board_notifications_enabled && !second_conv.board_notifications_enabled);

    let milestone = store.create_milestone(
        &NewMilestone {
            project_id: project_id.clone(),
            title: String::from("Release 1"),
            description: String::new(),
        },
        &BoardEventActor::user(),
    )?;
    let pm_draft = attach_draft(
        &store,
        DraftTarget::Milestone(milestone.id),
        DraftKind::Design,
        "Arch spec",
        "spec.md",
        Some(second_conv.id),
    )?;
    assert_eq!(pm_draft.last_touched_conversation_id, Some(second_conv.id));

    let long_feedback = "A".repeat(250);
    assert_eq!(
        decide_draft(
            &store,
            pm_draft.id,
            DraftDecisionAction::Reject,
            &long_feedback
        )?
        .status,
        DraftStatus::Rejected
    );
    assert_eq!(
        store.list_pending_draft_rejection_conversations()?,
        vec![second_conv.id]
    );
    let pending_v1 = store.list_pending_draft_rejections_for_conversation(second_conv.id)?;
    assert_eq!(pending_v1.len(), 1);
    assert_eq!(pending_v1[0].draft.id, pm_draft.id);
    assert_eq!(pending_v1[0].draft.feedback, long_feedback);
    let seq_v1 = pending_v1[0].event_seq;
    assert_eq!(seq_v1, store.latest_board_event_cursor(&project_id)?);

    let updated_feedback = "Second pass feedback with concrete changes.";
    assert_eq!(
        decide_draft(
            &store,
            pm_draft.id,
            DraftDecisionAction::Reject,
            updated_feedback
        )?
        .feedback,
        updated_feedback
    );
    let pending_v2 = store.list_pending_draft_rejections_for_conversation(second_conv.id)?;
    assert_eq!(pending_v2.len(), 1);
    assert!(pending_v2[0].event_seq > seq_v1);
    assert_eq!(pending_v2[0].draft.feedback, updated_feedback);

    assert_eq!(
        decide_draft(&store, pm_draft.id, DraftDecisionAction::Approve, "")?.status,
        DraftStatus::Approved
    );
    assert!(
        store
            .list_pending_draft_rejection_conversations()?
            .is_empty()
    );

    assert_eq!(
        decide_draft(
            &store,
            pm_draft.id,
            DraftDecisionAction::Reject,
            "Before dismiss"
        )?
        .status,
        DraftStatus::Rejected
    );
    assert_eq!(
        store.list_pending_draft_rejection_conversations()?,
        vec![second_conv.id]
    );
    assert_eq!(
        decide_draft(&store, pm_draft.id, DraftDecisionAction::Dismiss, "")?.status,
        DraftStatus::Dismissed
    );
    assert!(
        store
            .list_pending_draft_rejection_conversations()?
            .is_empty()
    );
    Ok(())
}

#[test]
fn cas_clear_protects_concurrent_re_rejection_and_respects_stopped_state()
-> Result<(), DraftTestError> {
    let dir = TempDirGuard::new("beamshift-draft-reject-cas")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, &dir.path, "proj-cas")?;
    let first_conv = store.create_conversation(&project_id)?;
    let pm_conv = store.create_conversation(&project_id)?;
    assert!(first_conv.board_notifications_enabled && !pm_conv.board_notifications_enabled);
    let initial_cursor = pm_conv.board_notifications_cursor;

    let task_id = create_task(&store, &project_id, None, "CAS draft task")?;
    let draft = attach_draft(
        &store,
        DraftTarget::Task(task_id),
        DraftKind::Design,
        "Card mockup",
        "card.html",
        Some(pm_conv.id),
    )?;
    assert_eq!(
        decide_draft(
            &store,
            draft.id,
            DraftDecisionAction::Reject,
            "First rejection"
        )?
        .status,
        DraftStatus::Rejected
    );
    let seq1 = store.list_pending_draft_rejections_for_conversation(pm_conv.id)?[0].event_seq;

    let stopped_ids = store.append_blocks(
        pm_conv.id,
        &[NewBlock::visible(BlockPayload::Status {
            kind: StatusKind::Interrupted { detail: None },
        })],
    )?;
    assert_eq!(stopped_ids.len(), 1);
    assert_eq!(
        try_append_rejection(&store, pm_conv.id, draft.id, seq1, "First rejection", true)?,
        BoardNotificationAppendOutcome::SkippedStopped
    );
    assert_eq!(
        store
            .list_pending_draft_rejections_for_conversation(pm_conv.id)?
            .len(),
        1
    );

    assert_eq!(
        decide_draft(
            &store,
            draft.id,
            DraftDecisionAction::Reject,
            "Concurrent second"
        )?
        .status,
        DraftStatus::Rejected
    );
    let seq2 = store.list_pending_draft_rejections_for_conversation(pm_conv.id)?[0].event_seq;
    assert!(seq2 > seq1);

    assert_eq!(
        try_append_rejection(&store, pm_conv.id, draft.id, seq1, "First rejection", false)?,
        BoardNotificationAppendOutcome::AlreadyAdvanced
    );
    let still_pending = store.list_pending_draft_rejections_for_conversation(pm_conv.id)?;
    assert_eq!(still_pending.len(), 1);
    assert_eq!(still_pending[0].event_seq, seq2);
    assert_eq!(store.list_blocks(pm_conv.id)?.len(), 1);

    assert!(matches!(
        try_append_rejection(
            &store,
            pm_conv.id,
            draft.id,
            seq2,
            "Concurrent second",
            false
        )?,
        BoardNotificationAppendOutcome::Appended(_)
    ));
    assert!(
        store
            .list_pending_draft_rejections_for_conversation(pm_conv.id)?
            .is_empty()
    );
    assert_eq!(store.list_blocks(pm_conv.id)?.len(), 2);
    assert_eq!(
        store
            .get_conversation(pm_conv.id)?
            .map(|conv| conv.board_notifications_cursor),
        Some(initial_cursor)
    );
    assert_eq!(
        try_append_rejection(
            &store,
            pm_conv.id,
            draft.id,
            seq2,
            "Concurrent second",
            false
        )?,
        BoardNotificationAppendOutcome::AlreadyAdvanced
    );
    Ok(())
}

#[test]
fn moving_or_deleting_conversation_clears_draft_links_and_pending_rejections()
-> Result<(), DraftTestError> {
    let dir = TempDirGuard::new("beamshift-draft-move-delete")?;
    let store = SqliteStore::open(&dir.path)?;
    let proj_a = create_project(&store, &dir.path, "proj-a")?;
    let proj_b = create_project(&store, &dir.path, "proj-b")?;

    let conv_move = store.create_conversation(&proj_a)?;
    let conv_delete = store.create_conversation(&proj_a)?;
    let task_id = create_task(&store, &proj_a, None, "Ownership task")?;

    let draft_move = attach_draft(
        &store,
        DraftTarget::Task(task_id),
        DraftKind::Design,
        "Move draft",
        "move.html",
        Some(conv_move.id),
    )?;
    let draft_delete = attach_draft(
        &store,
        DraftTarget::Task(task_id),
        DraftKind::Design,
        "Delete draft",
        "delete.html",
        Some(conv_delete.id),
    )?;
    assert_eq!(
        decide_draft(
            &store,
            draft_move.id,
            DraftDecisionAction::Reject,
            "Before move"
        )?
        .status,
        DraftStatus::Rejected
    );
    assert_eq!(
        decide_draft(
            &store,
            draft_delete.id,
            DraftDecisionAction::Reject,
            "Before delete"
        )?
        .status,
        DraftStatus::Rejected
    );
    assert_eq!(
        store.list_pending_draft_rejection_conversations()?,
        vec![conv_move.id, conv_delete.id]
    );

    let moved = store.move_conversation(&proj_a, conv_move.id, &proj_b)?;
    assert_eq!(moved.conversation.project_id, Some(proj_b));
    let loaded_move = store
        .get_board_draft(draft_move.id)?
        .ok_or(DraftTestError::MissingDraft(draft_move.id))?;
    assert_eq!(loaded_move.last_touched_conversation_id, None);
    assert_eq!(
        store.list_pending_draft_rejection_conversations()?,
        vec![conv_delete.id]
    );

    assert_eq!(
        decide_draft(
            &store,
            draft_move.id,
            DraftDecisionAction::Reject,
            "After move"
        )?
        .status,
        DraftStatus::Rejected
    );
    assert!(
        store
            .list_pending_draft_rejections_for_conversation(conv_move.id)?
            .is_empty()
    );

    assert!(store.delete_conversation(&proj_a, conv_delete.id)?);
    let loaded_delete = store
        .get_board_draft(draft_delete.id)?
        .ok_or(DraftTestError::MissingDraft(draft_delete.id))?;
    assert_eq!(loaded_delete.last_touched_conversation_id, None);
    assert!(
        store
            .list_pending_draft_rejection_conversations()?
            .is_empty()
    );

    let cross_task_id = create_task(&store, &proj_a, None, "Cross check")?;
    let cross_draft = attach_draft(
        &store,
        DraftTarget::Task(cross_task_id),
        DraftKind::Design,
        "Cross conv",
        "cross.md",
        Some(conv_move.id),
    )?;
    assert_eq!(cross_draft.last_touched_conversation_id, None);
    Ok(())
}

#[test]
fn cursor_advancing_append_cas_does_not_clobber_concurrent_rerejection()
-> Result<(), DraftTestError> {
    let dir = TempDirGuard::new("beamshift-draft-cursor-cas")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, &dir.path, "proj-cursor-cas")?;
    let pm_conv = store.create_conversation(&project_id)?;
    assert!(pm_conv.board_notifications_enabled);
    let initial_cursor = pm_conv.board_notifications_cursor;
    let task_id = create_task(&store, &project_id, None, "Cursor CAS task")?;

    let draft = attach_draft(
        &store,
        DraftTarget::Task(task_id),
        DraftKind::Design,
        "Cursor CAS draft",
        "cursor-cas.html",
        Some(pm_conv.id),
    )?;
    assert_eq!(
        decide_draft(
            &store,
            draft.id,
            DraftDecisionAction::Reject,
            "Initial feedback"
        )?
        .status,
        DraftStatus::Rejected
    );
    let seq1 = store.list_pending_draft_rejections_for_conversation(pm_conv.id)?[0].event_seq;
    assert!(seq1 > initial_cursor);

    assert_eq!(
        decide_draft(
            &store,
            draft.id,
            DraftDecisionAction::Reject,
            "Concurrent newer feedback"
        )?
        .status,
        DraftStatus::Rejected
    );
    let seq2 = store.list_pending_draft_rejections_for_conversation(pm_conv.id)?[0].event_seq;
    assert!(seq2 > seq1);

    let stale_ref = PendingDraftRejectionRef {
        draft_id: draft.id,
        event_seq: seq1,
    };
    let outcome = store.try_append_board_notification(
        pm_conv.id,
        BoardNotificationCursorUpdate::Advance {
            expected_cursor: initial_cursor,
            new_cursor: seq1,
        },
        &[stale_ref],
        &rejection_block(seq1, "Initial feedback"),
        false,
    )?;
    assert!(matches!(
        outcome,
        BoardNotificationAppendOutcome::Appended(_)
    ));

    let refreshed = store
        .get_conversation(pm_conv.id)?
        .map(|conv| conv.board_notifications_cursor);
    assert_eq!(refreshed, Some(seq1));

    let remaining = store.list_pending_draft_rejections_for_conversation(pm_conv.id)?;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].event_seq, seq2);
    assert_eq!(remaining[0].draft.feedback, "Concurrent newer feedback");
    Ok(())
}

#[test]
fn latest_conversation_block_id_tracks_appended_tail() -> Result<(), DraftTestError> {
    let dir = TempDirGuard::new("beamshift-latest-block-id")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, &dir.path, "proj-latest-block")?;
    let conv = store.create_conversation(&project_id)?;

    assert_eq!(store.latest_conversation_block_id(conv.id)?, None);

    let first_ids = store.append_blocks(
        conv.id,
        &[NewBlock::visible(BlockPayload::Status {
            kind: StatusKind::Interrupted { detail: None },
        })],
    )?;
    assert_eq!(first_ids.len(), 1);
    assert_eq!(
        store.latest_conversation_block_id(conv.id)?,
        Some(first_ids[0])
    );

    let second_ids = store.append_blocks(conv.id, &[rejection_block(5, "Follow-up")])?;
    assert_eq!(second_ids.len(), 1);
    assert_eq!(
        store.latest_conversation_block_id(conv.id)?,
        Some(second_ids[0])
    );
    Ok(())
}

#[test]
fn retired_technical_draft_ledger_row_loads_as_design_without_rewriting_ledger()
-> Result<(), DraftTestError> {
    let dir = TempDirGuard::new("beamshift-legacy-technical-draft")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, &dir.path, "proj-legacy-tech")?;
    let task_id = create_task(&store, &project_id, None, "Legacy draft task")?;
    let draft = attach_draft(
        &store,
        DraftTarget::Task(task_id),
        DraftKind::Design,
        "Legacy spec",
        "specs/legacy.md",
        None,
    )?;

    let conn = Connection::open(dir.path.join("state.db"))?;
    let updated = conn.execute(
        "UPDATE board_fact_draft_kind SET kind = 'technical' WHERE draft_id = ?1;",
        [draft.id.as_i64()],
    )?;
    assert_eq!(updated, 1);
    drop(conn);

    let reloaded = SqliteStore::open(&dir.path)?;
    let loaded = reloaded
        .get_board_draft(draft.id)?
        .ok_or(DraftTestError::MissingDraft(draft.id))?;
    assert_eq!(loaded.id, draft.id);
    assert_eq!(loaded.kind, DraftKind::Design);
    assert_eq!(loaded.title, "Legacy spec");
    assert_eq!(loaded.file_path, "specs/legacy.md");
    assert_eq!(loaded.status, DraftStatus::Waiting);

    let board = reloaded.load_board(&project_id)?;
    assert_eq!(board.drafts.len(), 1);
    assert_eq!(board.drafts[0].id, draft.id);
    assert_eq!(board.drafts[0].kind, DraftKind::Design);

    let verify_conn = Connection::open(dir.path.join("state.db"))?;
    let stored_kind: String = verify_conn.query_row(
        "SELECT kind FROM board_fact_draft_kind WHERE draft_id = ?1;",
        [draft.id.as_i64()],
        |row| row.get(0),
    )?;
    assert_eq!(stored_kind, "technical");
    Ok(())
}

fn seed_v63_legacy_draft_db(db_path: &Path) -> Result<(), DraftTestError> {
    let mut conn = Connection::open(db_path)?;
    configure_connection(&conn)?;
    let pre_v64: Vec<_> = migrations::MIGRATIONS
        .iter()
        .copied()
        .filter(|migration| migration.version < SchemaVersion::new(64))
        .collect();
    apply_migrations(&mut conn, &pre_v64, &crate::build_permission_registry()?)?;
    conn.execute_batch(
        "INSERT INTO projects (id, name, root_path, source_kind, remote_url, is_implicit, created_at, updated_at)
         VALUES ('proj-v64', 'V64 Project', '/tmp/proj-v64', 'local', NULL, 0, 100, 100);
         INSERT INTO board_entries (row_id, project_id, actor_kind, actor_label, actor_subject, actor_link_id, created_at)
         VALUES (1, 'proj-v64', 'user', 'User', NULL, NULL, 100);
         INSERT INTO board_entry_facts (entry_row_id, fact_index, fact_kind, entity_kind, entity_id)
         VALUES
           (1, 0, 'task_title', 'task', 1),
           (1, 1, 'task_stored_status', 'task', 1),
           (1, 2, 'draft_target', 'draft', 1),
           (1, 3, 'draft_kind', 'draft', 1),
           (1, 4, 'draft_title', 'draft', 1),
           (1, 5, 'draft_file_path', 'draft', 1),
           (1, 6, 'draft_author', 'draft', 1),
           (1, 7, 'draft_status', 'draft', 1);
         INSERT INTO board_fact_task_title (entry_row_id, fact_index, task_id, title)
         VALUES (1, 0, 1, 'Legacy task');
         INSERT INTO board_fact_task_stored_status (entry_row_id, fact_index, task_id, status)
         VALUES (1, 1, 1, 'in_progress');
         INSERT INTO board_fact_draft_target (entry_row_id, fact_index, draft_id, task_id, milestone_id)
         VALUES (1, 2, 1, 1, NULL);
         INSERT INTO board_fact_draft_kind (entry_row_id, fact_index, draft_id, kind)
         VALUES (1, 3, 1, 'design');
         INSERT INTO board_fact_draft_title (entry_row_id, fact_index, draft_id, title)
         VALUES (1, 4, 1, 'Legacy unslugged');
         INSERT INTO board_fact_draft_file_path (entry_row_id, fact_index, draft_id, file_path)
         VALUES (1, 5, 1, 'drafts/legacy.html');
         INSERT INTO board_fact_draft_author (entry_row_id, fact_index, draft_id, author)
         VALUES (1, 6, 1, 'PM');
         INSERT INTO board_fact_draft_status (entry_row_id, fact_index, draft_id, status)
         VALUES (1, 7, 1, 'waiting');
         INSERT INTO board_entity_sequences (entity_kind, last_id)
         VALUES ('task', 1), ('draft', 1)
         ON CONFLICT(entity_kind) DO UPDATE SET last_id = excluded.last_id;",
    )?;
    Ok(())
}

#[test]
fn migration_v64_upgrades_from_v63_and_derives_draft_superseding_without_mutating_older_drafts()
-> Result<(), DraftTestError> {
    let dir = TempDirGuard::new("beamshift-migration-v64-draft-slugs")?;
    let db_path = dir.path.join("state.db");
    seed_v63_legacy_draft_db(&db_path)?;

    let store = SqliteStore::open(&dir.path)?;
    assert_eq!(store.status()?.schema_version, SchemaVersion::new(67));

    let legacy = store
        .get_board_draft(DraftId::new(1))?
        .ok_or(DraftTestError::MissingDraft(DraftId::new(1)))?;
    assert_eq!(legacy.slug, None);
    assert_eq!(legacy.status, DraftStatus::Waiting);
    assert_eq!(legacy.stored_status, StoredDraftStatus::Waiting);
    assert_eq!(legacy.superseded_by, None);

    let slug = DraftSlug::parse("Hero-Card")?;
    let v1 = store.create_board_draft(
        DraftTarget::Task(TaskId::new(1)),
        &NewBoardDraft::new(DraftKind::Design, "Hero v1", "drafts/hero-v1.html", "PM")?
            .with_slug(slug.clone()),
        &BoardEventActor::user(),
    )?;
    let v2 = store.create_board_draft(
        DraftTarget::Task(TaskId::new(1)),
        &NewBoardDraft::new(DraftKind::Design, "Hero v2", "drafts/hero-v2.html", "PM")?
            .with_slug(slug.clone()),
        &BoardEventActor::user(),
    )?;
    assert_eq!(v2.status, DraftStatus::Waiting);
    assert_eq!(v2.superseded_by, None);

    let v1_reloaded = store
        .get_board_draft(v1.id)?
        .ok_or(DraftTestError::MissingDraft(v1.id))?;
    assert_eq!(v1_reloaded.status, DraftStatus::Superseded);
    assert_eq!(v1_reloaded.stored_status, StoredDraftStatus::Waiting);
    assert_eq!(v1_reloaded.superseded_by, Some(v2.id));

    let verify_conn = Connection::open(&db_path)?;
    let v1_status_fact_count: i64 = verify_conn.query_row(
        "SELECT COUNT(*) FROM board_fact_draft_status WHERE draft_id = ?1;",
        [v1.id.as_i64()],
        |row| row.get(0),
    )?;
    assert_eq!(v1_status_fact_count, 1);
    drop(verify_conn);

    let decision = DraftDecision::new(DraftDecisionAction::Approve, "")?;
    assert!(matches!(
        store.decide_board_draft(v1.id, &decision),
        Err(StoreError::DraftSuperseded { id, superseded_by })
            if id == v1.id.as_i64() && superseded_by == Some(v2.id.as_i64())
    ));

    assert!(store.delete_board_draft(v2.id)?.is_some());
    let v1_restored = store
        .get_board_draft(v1.id)?
        .ok_or(DraftTestError::MissingDraft(v1.id))?;
    assert_eq!(v1_restored.status, DraftStatus::Waiting);
    assert_eq!(v1_restored.superseded_by, None);

    let approved = store.decide_board_draft(v1.id, &decision)?;
    assert_eq!(approved.status, DraftStatus::Approved);
    assert_eq!(approved.stored_status, StoredDraftStatus::Approved);

    let reopened = SqliteStore::open(&dir.path)?;
    let persisted = reopened
        .get_board_draft(v1.id)?
        .ok_or(DraftTestError::MissingDraft(v1.id))?;
    assert_eq!(persisted.slug.as_ref(), Some(&slug));
    assert_eq!(persisted.status, DraftStatus::Approved);
    Ok(())
}
