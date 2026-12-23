// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use beamshift_core::board::{
    AuthorKind, BoardAuthor, BoardStore, FieldPatch, MilestonePatch, NewMilestone, NewTask,
    NewTaskRelation, TaskPatch, TaskRelationKind, TaskStatus, TaskTrack,
};
use beamshift_core::board_comment::NewTaskComment;
use beamshift_core::board_draft::{
    DraftDecision, DraftDecisionAction, DraftKind, DraftStatus, DraftTarget, NewBoardDraft,
};
use beamshift_core::board_event::BoardEventKind;
use beamshift_core::board_evidence::{NewTaskEvidence, TaskEvidenceKind};
use beamshift_core::board_request::{NewTaskRequest, TaskRequestResolution, TaskRequestStatus};
use beamshift_core::ledger::ConversationId;
use beamshift_core::mcp_auth::{McpPrincipal, McpRole, McpSubject};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};

use crate::{SqliteStore, StoreError};

#[derive(Debug)]
enum EventTestError {
    Io(std::io::Error),
    Store(StoreError),
    Core(&'static str),
}

impl std::fmt::Display for EventTestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::Core(msg) => formatter.write_str(msg),
        }
    }
}

impl std::error::Error for EventTestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::Core(_) => None,
        }
    }
}

impl From<std::io::Error> for EventTestError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<StoreError> for EventTestError {
    fn from(value: StoreError) -> Self {
        Self::Store(value)
    }
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, EventTestError> {
        let mut bytes = [0_u8; 8];
        getrandom::fill(&mut bytes).map_err(|_| EventTestError::Core("random failed"))?;
        let mut suffix = String::with_capacity(16);
        for byte in bytes {
            write!(&mut suffix, "{byte:02x}").map_err(|_| EventTestError::Core("format suffix"))?;
        }
        let path = std::env::temp_dir().join(format!("{prefix}-{suffix}"));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path) {
            tracing::warn!(path = %self.path.display(), %err, "cleanup temp dir");
        }
    }
}

fn seed_sample_board_mutations(
    store: &SqliteStore,
    project_id: &ProjectId,
    pm: &McpPrincipal,
) -> Result<(), EventTestError> {
    let pm_actor = pm.event_actor();
    let milestone = store.create_milestone(
        &NewMilestone {
            project_id: project_id.clone(),
            title: String::from("M1"),
            description: String::new(),
        },
        &pm_actor,
    )?;
    let updated_milestone = store.update_milestone(
        milestone.id,
        Some(project_id),
        &MilestonePatch {
            title: Some(String::from("M1 renamed")),
            description: None,
        },
        &pm_actor,
    )?;
    assert_eq!(updated_milestone.title, "M1 renamed");

    let task = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: Some(milestone.id),
            title: String::from("Ship notifications"),
            description: String::new(),
            status: Some(TaskStatus::Ready),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        None,
    )?;

    let guard = pm.task_write_guard(true);
    let moved = store.update_task(
        task.id,
        &TaskPatch {
            status: Some(TaskStatus::InProgress),
            ..TaskPatch::default()
        },
        Some(&guard),
    )?;
    assert_eq!(moved.status, TaskStatus::InProgress);

    let comment_input = NewTaskComment::new(
        None,
        BoardAuthor::new(AuthorKind::Agent, "Project Manager")
            .map_err(|_| EventTestError::Core("author"))?,
        String::from("Starting work"),
    )
    .map_err(|_| EventTestError::Core("comment"))?;
    let comment = store.create_task_comment(task.id, &comment_input, Some(&guard))?;
    assert!(comment.id.as_i64() > 0);

    let evidence_input = NewTaskEvidence::new(
        TaskEvidenceKind::Note,
        "Verified",
        String::new(),
        "",
        BoardAuthor::user(),
    )
    .map_err(|_| EventTestError::Core("evidence"))?;
    let evidence = store.create_task_evidence(task.id, &evidence_input, None)?;
    assert!(evidence.id.as_i64() > 0);

    let request_input = NewTaskRequest::new("Need feedback?", BoardAuthor::user())
        .map_err(|_| EventTestError::Core("request"))?;
    let request = store.create_task_request(task.id, &request_input, None)?;
    let resolution = TaskRequestResolution::answered("Looks good")
        .map_err(|_| EventTestError::Core("resolution"))?;
    let resolved = store.resolve_task_request(request.id, &resolution)?;
    assert_eq!(resolved.status, TaskRequestStatus::Answered);

    let deleted_req = store.delete_task_request(request.id)?;
    assert!(deleted_req);

    let draft_input = NewBoardDraft::new(DraftKind::Design, "UI Draft", "draft.html", "PM")
        .map_err(|_| EventTestError::Core("draft"))?;
    let draft = store.create_board_draft(DraftTarget::Task(task.id), &draft_input, &pm_actor)?;
    let decision = DraftDecision::new(DraftDecisionAction::Approve, "")
        .map_err(|_| EventTestError::Core("decision"))?;
    let decided = store.decide_board_draft(draft.id, &decision)?;
    assert_eq!(decided.status, DraftStatus::Approved);
    Ok(())
}

#[test]
fn records_board_events_monotonically_with_actor_identity_and_pagination()
-> Result<(), EventTestError> {
    let dir = TempDir::new("beamshift-board-events")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = ProjectId::new("proj-events");
    let created_project = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Events Project"),
        root_path: String::from("/tmp/proj-events"),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created_project.id, project_id);
    assert_eq!(store.latest_board_event_cursor(&project_id)?, 0);

    let pm = McpPrincipal::for_role(
        String::from("jti-pm"),
        McpSubject::ManagerConversation(ConversationId::new(9)),
        project_id.clone(),
        McpRole::ProjectManager,
        String::from("Project Manager"),
    );
    seed_sample_board_mutations(&store, &project_id, &pm)?;

    let all = store.list_board_events_since(&project_id, 0, 100)?;
    assert_eq!(all.len(), 11);
    let kinds: Vec<BoardEventKind> = all.iter().map(|event| event.kind).collect();
    assert_eq!(
        kinds,
        vec![
            BoardEventKind::MilestoneCreated,
            BoardEventKind::MilestoneUpdated,
            BoardEventKind::TaskCreated,
            BoardEventKind::TaskStatusMoved,
            BoardEventKind::CommentAdded,
            BoardEventKind::EvidenceAdded,
            BoardEventKind::RequestCreated,
            BoardEventKind::RequestAnswered,
            BoardEventKind::RequestDeleted,
            BoardEventKind::DraftAttached,
            BoardEventKind::DraftDecided,
        ]
    );
    for window in all.windows(2) {
        assert!(window[0].seq < window[1].seq);
    }
    assert_eq!(all[0].actor_subject.as_deref(), Some("manager:9"));
    assert_eq!(all[2].actor_subject, None);
    assert_eq!(all[3].actor_subject.as_deref(), Some("manager:9"));
    assert_eq!(all[9].actor_kind, AuthorKind::Agent);
    assert_eq!(all[9].actor_subject.as_deref(), Some("manager:9"));

    let board = store.load_board(&project_id)?;
    assert_eq!(board.latest_cursor, all[10].seq);
    assert_eq!(store.latest_board_event_cursor(&project_id)?, all[10].seq);

    let page = store.list_board_events_since(&project_id, all[3].seq, 3)?;
    assert_eq!(page.len(), 3);
    assert_eq!(page[0].seq, all[4].seq);
    assert_eq!(page[2].seq, all[6].seq);

    Ok(())
}

#[test]
fn records_previous_track_previous_parent_and_both_relation_sides() -> Result<(), EventTestError> {
    let dir = TempDir::new("beamshift-board-events-sides")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = ProjectId::new("proj-sides");
    let created_project = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Sides Project"),
        root_path: String::from("/tmp/proj-sides"),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created_project.id, project_id);

    let parent_a = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Parent A"),
            description: String::new(),
            status: Some(TaskStatus::InProgress),
            track: Some(TaskTrack::Orchestrated),
            task_type: None,
        },
        None,
    )?;
    let parent_b = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Parent B"),
            description: String::new(),
            status: Some(TaskStatus::InProgress),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        None,
    )?;
    let child = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: Some(parent_a.id),
            milestone_id: None,
            title: String::from("Child"),
            description: String::new(),
            status: None,
            track: None,
            task_type: None,
        },
        None,
    )?;
    assert_eq!(child.track, TaskTrack::Orchestrated);

    let updated = store.update_task(
        child.id,
        &TaskPatch {
            parent_task_id: FieldPatch::Set(parent_b.id),
            ..TaskPatch::default()
        },
        None,
    )?;
    assert_eq!(updated.track, TaskTrack::Manual);
    assert_eq!(updated.parent_task_id, Some(parent_b.id));

    let rel = store.create_task_relation(
        &NewTaskRelation {
            project_id: project_id.clone(),
            from_task_id: parent_a.id,
            to_task_id: parent_b.id,
            kind: TaskRelationKind::DependsOn,
        },
        None,
    )?;
    let removed = store.delete_task_relation(rel.id, None)?;
    assert_eq!(removed, Some(rel));

    let events = store.list_board_events_since(&project_id, 0, 20)?;
    assert_eq!(events.len(), 6);

    let reparent_event = &events[3];
    assert_eq!(reparent_event.task_id, Some(child.id));
    assert_eq!(reparent_event.parent_task_id, Some(parent_b.id));
    assert_eq!(reparent_event.previous_parent_task_id, Some(parent_a.id));
    assert_eq!(reparent_event.track, Some(TaskTrack::Manual));
    assert_eq!(reparent_event.previous_track, Some(TaskTrack::Orchestrated));

    for rel_event in [&events[4], &events[5]] {
        assert_eq!(rel_event.kind, BoardEventKind::RelationChanged);
        assert_eq!(rel_event.task_id, Some(parent_a.id));
        assert_eq!(rel_event.secondary_task_id, Some(parent_b.id));
        assert_eq!(rel_event.track, Some(TaskTrack::Orchestrated));
        assert_eq!(rel_event.previous_track, Some(TaskTrack::Manual));
    }

    Ok(())
}
