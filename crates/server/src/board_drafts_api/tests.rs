// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use beamshift_contracts::{
    CreateBoardDraftRequest, DecideBoardDraftRequest, DraftDecisionActionWire, DraftKindWire,
    DraftStatusWire,
};
use beamshift_core::board::{BoardStore, NewMilestone, NewTask, TaskStatus};
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};

use crate::api::tests::StopVmRouteFixture;
use crate::auth_test_support::owner_session;

use super::{create_milestone_draft, create_task_draft, decide_draft, delete_draft};

fn next_signal(
    rx: &mut tokio::sync::mpsc::Receiver<beamshift_ledger::bus::PushEnvelope<ChangeSignal>>,
) -> Result<ChangeSignal, Box<dyn Error>> {
    let envelope = rx
        .try_recv()
        .map_err(|err| format!("expected board change signal on bus: {err}"))?;
    Ok(envelope.event)
}

fn unexpected_api_error(operation: &str, err: crate::board_api::BoardApiError) -> String {
    let status = err.into_response().status();
    format!("{operation} failed with status {status}")
}

#[tokio::test]
async fn decide_draft_publishes_board_change_for_project_across_all_actions()
-> Result<(), Box<dyn Error>> {
    let (fixture, tabs_changed) = StopVmRouteFixture::new("beamshift-draft-decide-bus").await?;
    drop(tabs_changed);
    let project_id = ProjectId::new("proj-draft-decide");
    drop(
        fixture.context.store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Draft Decide"),
            root_path: fixture
                .context
                .data_dir
                .join("repo")
                .to_string_lossy()
                .into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?,
    );
    let task = fixture.context.store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Reviewable task"),
            description: String::new(),
            status: Some(TaskStatus::InReview),
            track: None,
            task_type: None,
        },
        None,
    )?;

    let (mut rx, _) = fixture.context.bus.attach(None);
    let session = owner_session(&fixture.context.store)?;
    let (create_status, Json(created)) = create_task_draft(
        session.clone(),
        State(Arc::clone(&fixture.context)),
        Path(task.id.as_i64()),
        Json(CreateBoardDraftRequest {
            kind: DraftKindWire::Design,
            slug: None,
            title: String::from("Design pass"),
            file_path: String::from(".cache/specs/design.html"),
            author: String::from("Agent"),
        }),
    )
    .await
    .map_err(|err| unexpected_api_error("create_task_draft", err))?;
    assert_eq!(create_status, StatusCode::CREATED);
    let expected = ChangeSignal::for_project(ChangeTopic::Board, project_id.clone());
    assert_eq!(next_signal(&mut rx)?, expected);

    let decisions = [
        (
            DraftDecisionActionWire::Approve,
            "",
            DraftStatusWire::Approved,
        ),
        (
            DraftDecisionActionWire::Reject,
            "Tighten the header spacing.",
            DraftStatusWire::Rejected,
        ),
        (
            DraftDecisionActionWire::Dismiss,
            "",
            DraftStatusWire::Dismissed,
        ),
    ];

    for (action, feedback, expected_status) in decisions {
        let Json(decided) = decide_draft(
            session.clone(),
            State(Arc::clone(&fixture.context)),
            Path(created.id),
            Json(DecideBoardDraftRequest {
                action,
                feedback: feedback.to_owned(),
            }),
        )
        .await
        .map_err(|err| unexpected_api_error("decide_draft", err))?;
        assert_eq!(decided.id, created.id);
        assert_eq!(decided.status, expected_status);
        assert_eq!(decided.feedback, feedback);
        assert_eq!(next_signal(&mut rx)?, expected);
    }

    Ok(())
}

#[tokio::test]
async fn create_milestone_draft_and_delete_draft_publish_board_change_for_project()
-> Result<(), Box<dyn Error>> {
    let (fixture, tabs_changed) = StopVmRouteFixture::new("beamshift-draft-milestone-bus").await?;
    drop(tabs_changed);
    let project_id = ProjectId::new("proj-draft-milestone");
    drop(
        fixture.context.store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Draft Milestone"),
            root_path: fixture
                .context
                .data_dir
                .join("repo")
                .to_string_lossy()
                .into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?,
    );
    let milestone = fixture.context.store.create_milestone(
        &NewMilestone {
            project_id: project_id.clone(),
            title: String::from("Alpha"),
            description: String::new(),
        },
        &beamshift_core::board_event::BoardEventActor::user(),
    )?;

    let (mut rx, _) = fixture.context.bus.attach(None);
    let session = owner_session(&fixture.context.store)?;
    let expected = ChangeSignal::for_project(ChangeTopic::Board, project_id);

    let (create_status, Json(created)) = create_milestone_draft(
        session.clone(),
        State(Arc::clone(&fixture.context)),
        Path(milestone.id.as_i64()),
        Json(CreateBoardDraftRequest {
            kind: DraftKindWire::Design,
            slug: None,
            title: String::from("Milestone architecture"),
            file_path: String::from(".cache/specs/milestone.html"),
            author: String::from("Agent"),
        }),
    )
    .await
    .map_err(|err| unexpected_api_error("create_milestone_draft", err))?;
    assert_eq!(create_status, StatusCode::CREATED);
    assert_eq!(next_signal(&mut rx)?, expected);

    let delete_status = delete_draft(
        session,
        State(Arc::clone(&fixture.context)),
        Path(created.id),
    )
    .await
    .map_err(|err| unexpected_api_error("delete_draft", err))?;
    assert_eq!(delete_status, StatusCode::NO_CONTENT);
    assert_eq!(next_signal(&mut rx)?, expected);

    Ok(())
}

async fn seed_slug_api_task()
-> Result<(StopVmRouteFixture, beamshift_core::board::TaskId), Box<dyn Error>> {
    let (fixture, tabs_changed) = StopVmRouteFixture::new("beamshift-draft-slug-api").await?;
    drop(tabs_changed);
    let project_id = ProjectId::new("proj-draft-slug");
    drop(
        fixture.context.store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Draft Slug"),
            root_path: fixture
                .context
                .data_dir
                .join("repo")
                .to_string_lossy()
                .into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?,
    );
    let task = fixture.context.store.create_task(
        &NewTask {
            project_id,
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Slugged task"),
            description: String::new(),
            status: Some(TaskStatus::InReview),
            track: None,
            task_type: None,
        },
        None,
    )?;
    Ok((fixture, task.id))
}

#[tokio::test]
async fn draft_slug_superseding_blocks_stale_decisions_and_validates_slug_input()
-> Result<(), Box<dyn Error>> {
    use beamshift_contracts::StoredDraftStatusWire;

    let (fixture, task_id) = seed_slug_api_task().await?;
    let session = owner_session(&fixture.context.store)?;
    let bad_slug = create_task_draft(
        session.clone(),
        State(Arc::clone(&fixture.context)),
        Path(task_id.as_i64()),
        Json(CreateBoardDraftRequest {
            kind: DraftKindWire::Design,
            slug: Some(String::from("bad--slug")),
            title: String::from("Bad slug"),
            file_path: String::from("drafts/bad.html"),
            author: String::from("Agent"),
        }),
    )
    .await;
    assert_eq!(
        bad_slug.err().map(|err| err.into_response().status()),
        Some(StatusCode::BAD_REQUEST)
    );

    let (_, Json(v1)) = create_task_draft(
        session.clone(),
        State(Arc::clone(&fixture.context)),
        Path(task_id.as_i64()),
        Json(CreateBoardDraftRequest {
            kind: DraftKindWire::Design,
            slug: Some(String::from("Hero-View")),
            title: String::from("Hero v1"),
            file_path: String::from("drafts/hero-v1.html"),
            author: String::from("Agent"),
        }),
    )
    .await
    .map_err(|err| unexpected_api_error("create v1", err))?;
    assert_eq!(v1.slug.as_deref(), Some("hero-view"));
    assert_eq!(v1.status, DraftStatusWire::Waiting);
    assert_eq!(v1.stored_status, Some(StoredDraftStatusWire::Waiting));
    assert_eq!(v1.superseded_by, None);

    let (_, Json(v2)) = create_task_draft(
        session.clone(),
        State(Arc::clone(&fixture.context)),
        Path(task_id.as_i64()),
        Json(CreateBoardDraftRequest {
            kind: DraftKindWire::Design,
            slug: Some(String::from("hero-view")),
            title: String::from("Hero v2"),
            file_path: String::from("drafts/hero-v2.html"),
            author: String::from("Agent"),
        }),
    )
    .await
    .map_err(|err| unexpected_api_error("create v2", err))?;
    assert_eq!(v2.status, DraftStatusWire::Waiting);

    let decide_stale = decide_draft(
        session.clone(),
        State(Arc::clone(&fixture.context)),
        Path(v1.id),
        Json(DecideBoardDraftRequest {
            action: DraftDecisionActionWire::Approve,
            feedback: String::new(),
        }),
    )
    .await;
    assert_eq!(
        decide_stale.err().map(|err| err.into_response().status()),
        Some(StatusCode::CONFLICT)
    );

    let delete_v2 = delete_draft(
        session.clone(),
        State(Arc::clone(&fixture.context)),
        Path(v2.id),
    )
    .await
    .map_err(|err| unexpected_api_error("delete v2", err))?;
    assert_eq!(delete_v2, StatusCode::NO_CONTENT);

    let Json(decided_v1) = decide_draft(
        session,
        State(Arc::clone(&fixture.context)),
        Path(v1.id),
        Json(DecideBoardDraftRequest {
            action: DraftDecisionActionWire::Approve,
            feedback: String::new(),
        }),
    )
    .await
    .map_err(|err| unexpected_api_error("decide restored v1", err))?;
    assert_eq!(decided_v1.status, DraftStatusWire::Approved);
    assert_eq!(
        decided_v1.stored_status,
        Some(StoredDraftStatusWire::Approved)
    );
    assert_eq!(decided_v1.superseded_by, None);
    Ok(())
}
